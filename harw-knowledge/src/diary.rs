//! Typed diary entries and append-only daily persistence (§3 of
//! `docs/design/knowledge-surfaces.md`).
//!
//! # Verantwortung
//! Dieses Modul besitzt die Diary-Oberfläche: eine append-only Tagesdatei je
//! Agent (`knowledge/diary/<agent-id>/<YYYY-MM-DD>.md`, §3.1) sowie die
//! Retention/Rollup-Regel aus §3.3. Persistenz delegiert vollständig an
//! [`crate::store::KnowledgeStore`]'s Atomic-Write- und
//! Frontmatter-Helfer — dieses Modul öffnet nie selbst eine Datei zum
//! Schreiben, außer über `write_atomic`/`write_artifact`.
//!
//! # Strukturierte Seitendatei
//! Jeder [`append`] schreibt zusätzlich eine JSON-Zeile
//! ([`DiaryRecord`]: Zeit, Trigger, Text) nach
//! `diary/<agent-id>/<YYYY-MM-DD>.jsonl`. [`read_day_entries`] liest die
//! Einträge strukturiert und fällt auf das Zurückparsen des Markdowns
//! zurück, wenn die Seitendatei fehlt oder nicht zum `entry_count` der
//! Markdown-Datei passt (Altbestand, abgebrochener Append). Das Markdown
//! bleibt die kanonische, indexierte Quelle.
//!
//! # Herkunft
//! Ist der Speicher an eine Herkunft gebunden
//! ([`KnowledgeStore::with_write_origin`]), trägt jeder neue Eintrag sie als
//! Metadatenzeile `<!-- harw-origin: <label> -->` direkt unter seinem Kopf und
//! als Feld `origin` der JSON-Zeile. Solche Zeilen im Eintragstext werden vor
//! dem Schreiben entfernt; ein Eintrag ohne gültige Zeile hat eine unbekannte
//! Herkunft, nie eine allgemeine. Die Datei selbst trägt kein Label. Die
//! gewöhnlichen Lesewege lassen die Metadatenzeilen weg, die
//! `*_from_origins`-Varianten filtern je Eintrag.
//!
//! Zeilen im Text eines Eintrags mit bekannter Herkunft, die wie ein
//! Eintragskopf oder eine Rollup-Tagesüberschrift aussehen, werden um ein
//! Leerzeichen eingerückt, damit sein Text beisammenbleibt. Einträge ohne
//! Label bleiben bytegleich; aus ihrem Text kann daher in einem gefilterten
//! Rollup ein Datum als Tagesüberschrift erscheinen, aber kein weiterer Text.
//!
//! # Concurrency
//! [`append`] und [`gc`] serialisieren ihre Read-Modify-Write-Zyklen über
//! [`crate::lock::KnowledgeLock`] auf der Tages- bzw. Rollup-Datei —
//! prozessübergreifend und zwischen Threads.
//!
//! # Fehler
//! Jeder fehlschlagende Pfad liefert [`crate::error::KnowledgeError`] /
//! [`crate::error::KnowledgeResult`].

use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::artifact::{
    ArtifactId, ArtifactKind, Frontmatter, KnowledgeArtifact, KnowledgeOrigin, OriginFilter,
};
use crate::error::KnowledgeResult;
use crate::lock::KnowledgeLock;
use crate::store::{KnowledgeStore, hide_unverifiable_origin, parse_frontmatter};
use crate::visibility::{AgentId, VisibilityScope};

pub mod density_projection;

/// Why a diary entry was appended rather than edited in place.
///
/// Serialisiert als [`Self::label`] (`end-of-session`, `compaction`,
/// `dream-reflection`, `manual`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiaryTrigger {
    EndOfSession,
    Compaction,
    DreamReflection,
    Manual,
}

impl DiaryTrigger {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::EndOfSession => "end-of-session",
            Self::Compaction => "compaction",
            Self::DreamReflection => "dream-reflection",
            Self::Manual => "manual",
        }
    }

    /// Umkehrung von [`Self::label`]; `None` für unbekannte Bezeichnungen.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        [
            Self::EndOfSession,
            Self::Compaction,
            Self::DreamReflection,
            Self::Manual,
        ]
        .into_iter()
        .find(|trigger| trigger.label() == label.trim())
    }
}

/// Ein Diary-Eintrag in strukturierter Form (eine Zeile der
/// `.jsonl`-Seitendatei bzw. aus dem Markdown zurückgewonnen).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiaryRecord {
    /// Zeitpunkt des Eintrags.
    pub recorded_at: Timestamp,
    /// Auslöser.
    pub trigger: DiaryTrigger,
    /// Eintragstext.
    pub text: String,
    /// Herkunft; unbekannt, wenn die Zeile kein gültiges Label trägt.
    #[serde(default, skip_serializing_if = "KnowledgeOrigin::is_unknown")]
    pub origin: KnowledgeOrigin,
}

/// Ein Diary-Tag in strukturierter Form ([`read_day_entries`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiaryDay {
    /// Halter des Tagebuchs.
    pub agent_id: AgentId,
    /// Datum `YYYY-MM-DD`.
    pub date: String,
    /// Sichtbarkeit der Tagesdatei (aus dem Markdown-Frontmatter).
    pub visibility: VisibilityScope,
    /// Einträge in Schreibreihenfolge.
    pub entries: Vec<DiaryRecord>,
    /// `true`, wenn die Einträge aus der `.jsonl`-Seitendatei stammen;
    /// `false` beim Rückfall auf das Markdown.
    pub structured: bool,
}

/// One immutable append in a per-agent, per-day diary file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiaryEntry {
    pub agent_id: AgentId,
    pub recorded_at: Timestamp,
    pub trigger: DiaryTrigger,
    pub visibility: VisibilityScope,
    pub body: String,
}

impl DiaryEntry {
    #[must_use]
    pub fn render(&self) -> String {
        render_entry(
            self.recorded_at,
            self.trigger,
            &KnowledgeOrigin::Unknown,
            &self.body,
        )
    }
}

/// Rendert einen Eintragsabschnitt; nur eine bekannte Herkunft erzeugt eine
/// Metadatenzeile.
fn render_entry(
    recorded_at: Timestamp,
    trigger: DiaryTrigger,
    origin: &KnowledgeOrigin,
    body: &str,
) -> String {
    let metadata = origin
        .label()
        .map(|label| format!("{ORIGIN_LINE_PREFIX}{label}{ORIGIN_LINE_SUFFIX}\n\n"))
        .unwrap_or_default();
    format!(
        "### {} — {}\n\n{metadata}{body}\n",
        recorded_at.strftime("%H:%M:%S"),
        trigger.label(),
    )
}

/// Anfang und Ende der Metadatenzeile mit der Herkunft eines Eintrags.
const ORIGIN_LINE_PREFIX: &str = "<!-- harw-origin: ";
const ORIGIN_LINE_SUFFIX: &str = " -->";

/// Reservierter Zeilenanfang: solche Zeilen schreibt nur dieses Modul.
const ORIGIN_LINE_RESERVED: &str = "<!-- harw-origin:";

/// `true`, wenn eine Zeile mit dem reservierten Anfang beginnt.
fn is_reserved_line(line: &str) -> bool {
    line.trim_start().starts_with(ORIGIN_LINE_RESERVED)
}

/// Entfernt alle reservierten Zeilen aus einem Eintragstext, damit sein
/// Verfasser keine Herkunft vortäuschen kann — auch nicht hinter einem
/// nachgeahmten Eintragskopf. Alle übrigen Bytes bleiben gleich.
fn strip_reserved_lines(body: &str) -> String {
    body.split_inclusive('\n')
        .filter(|line| !is_reserved_line(line))
        .collect()
}

/// Inhalt einer mit `split_inclusive('\n')` gewonnenen Zeile ohne Zeilenende.
fn line_content(raw: &str) -> &str {
    raw.lines().next().unwrap_or_default()
}

/// Zerlegt einen `### HH:MM:SS — <trigger>`-Kopf in Zeit und Auslöser.
fn entry_header(line: &str) -> Option<(&str, &str)> {
    line.strip_prefix("### ")
        .and_then(|rest| rest.split_once(" — "))
}

/// Rückt Zeilen eines Eintragstexts, die [`split_sections`] oder
/// [`retain_origins`] als Gliederung läsen, um ein Leerzeichen ein. Markdown
/// zeigt sie weiter als Überschrift, der Text behält aber seine Herkunft.
fn indent_structure_lines(body: &str) -> String {
    let mut text = String::with_capacity(body.len());
    for raw in body.split_inclusive('\n') {
        let line = line_content(raw);
        if entry_header(line).is_some() || is_rollup_day_heading(line) {
            text.push(' ');
        }
        text.push_str(raw);
    }
    text
}

/// Sucht die Metadatenzeile in den Zeilen nach einem Eintragskopf.
///
/// Nur die erste nicht leere Zeile zählt. Liefert ihre Position und die
/// Herkunft; eine reservierte, aber ungültige Zeile gilt als Metadaten mit
/// unbekannter Herkunft.
fn origin_line(lines: &[&str]) -> Option<(usize, KnowledgeOrigin)> {
    let (position, line) = lines
        .iter()
        .map(|raw| line_content(raw))
        .enumerate()
        .find(|(_, line)| !line.trim().is_empty())?;
    is_reserved_line(line).then(|| {
        let origin = line
            .strip_prefix(ORIGIN_LINE_PREFIX)
            .and_then(|rest| rest.strip_suffix(ORIGIN_LINE_SUFFIX))
            .map(KnowledgeOrigin::from_label)
            .unwrap_or_default();
        (position, origin)
    })
}

/// Ein Abschnitt eines Diary-Bodys: ein Eintrag oder der Text vor dem ersten
/// Eintragskopf.
#[derive(Default)]
struct DiarySection<'a> {
    /// Zeit und Auslöser; `None` nur für den Text vor dem ersten Kopf.
    header: Option<(&'a str, &'a str)>,
    /// Herkunft des Eintrags.
    origin: KnowledgeOrigin,
    /// Zeilen samt Zeilenende, einschließlich Kopf, ohne Metadatenzeile und
    /// ohne die eine Leerzeile, die zu ihr gehört.
    lines: Vec<&'a str>,
}

/// Zerlegt einen rohen Diary-Body in seine Abschnitte.
fn split_sections(body: &str) -> Vec<DiarySection<'_>> {
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    let mut sections = Vec::new();
    let mut current = DiarySection::default();
    let mut index = 0;
    while let Some(&raw) = lines.get(index) {
        index += 1;
        let Some(header) = entry_header(line_content(raw)) else {
            current.lines.push(raw);
            continue;
        };
        let mut section = DiarySection {
            header: Some(header),
            origin: KnowledgeOrigin::Unknown,
            lines: vec![raw],
        };
        if let Some((offset, origin)) = origin_line(&lines[index..]) {
            section.origin = origin;
            section
                .lines
                .extend_from_slice(&lines[index..index + offset]);
            index += offset + 1;
            if lines.get(index).is_some_and(|raw| raw.trim().is_empty()) {
                index += 1;
            }
        }
        sections.push(std::mem::replace(&mut current, section));
    }
    sections.push(current);
    sections
}

/// Entfernt die Metadatenzeilen aus einem Diary-Body; das Ergebnis entspricht
/// dem eines Tages mit Einträgen ohne Label.
pub(crate) fn without_origin_lines(body: String) -> String {
    if !body.contains(ORIGIN_LINE_RESERVED) {
        return body;
    }
    split_sections(&body)
        .into_iter()
        .flat_map(|section| section.lines)
        .collect()
}

/// `true` für die `## <YYYY-MM-DD>`-Zwischenüberschrift eines Rollups.
fn is_rollup_day_heading(line: &str) -> bool {
    line.strip_prefix("## ")
        .is_some_and(|rest| is_day_key(rest.trim_end()))
}

/// Beschränkt eine roh gelesene Tages- oder Rollup-Datei auf die Einträge,
/// deren Herkunft `filter` zulässt.
///
/// # Beschreibung
/// Text außerhalb eines Eintrags hat eine unbekannte Herkunft. Das Datum eines
/// Rollup-Tages erscheint nur zusammen mit einer sichtbaren Zeile dieses Tages.
/// `entry_count` wird auf die sichtbaren Einträge gesetzt; Tags und Links der
/// Datei entfallen, wenn unbekannte Herkunft nicht erlaubt ist.
///
/// # Rückgabe
/// `None`, wenn nichts sichtbar bleibt.
pub(crate) fn retain_origins(
    mut artifact: KnowledgeArtifact,
    filter: &OriginFilter,
) -> Option<KnowledgeArtifact> {
    // Nur Tagesdateien tragen `date`; dort ist `## <Datum>` gewöhnlicher Text.
    let rollup = !artifact.frontmatter.extra.contains_key(DATE_KEY);
    let mut body = String::with_capacity(artifact.body.len());
    let mut kept_entries = 0u64;
    let mut kept_text = false;
    // Zurückgehaltene Tagesüberschrift samt direkt folgender Leerzeilen.
    let mut held_heading = String::new();
    let mut after_heading = false;
    for section in split_sections(&artifact.body) {
        let mut allowed = filter.allows(&section.origin);
        if allowed && section.header.is_some() {
            kept_entries += 1;
        }
        for raw in section.lines {
            if rollup && is_rollup_day_heading(line_content(raw)) {
                held_heading.clear();
                held_heading.push_str(raw);
                after_heading = true;
                // Bis zum nächsten Kopf gehört der Text zu keinem Eintrag.
                allowed = filter.unknown;
                continue;
            }
            let blank = raw.trim().is_empty();
            if blank && after_heading {
                held_heading.push_str(raw);
                continue;
            }
            after_heading = false;
            if !allowed {
                continue;
            }
            if !blank {
                body.push_str(&held_heading);
                held_heading.clear();
                kept_text = true;
            }
            body.push_str(raw);
        }
    }
    if !kept_text {
        return None;
    }
    artifact.body = body;
    artifact.frontmatter.extra.insert(
        ENTRY_COUNT_KEY.to_owned(),
        serde_json::Value::from(kept_entries),
    );
    if !filter.unknown {
        artifact.frontmatter.tags.clear();
        artifact.frontmatter.links.clear();
    }
    Some(artifact)
}

/// Standard-Aufbewahrungsfenster für Diary-Tagesdateien in Tagen (§3.3).
pub const DEFAULT_DIARY_RETENTION_DAYS: i64 = 90;

/// Länge eines `YYYY-MM-DD`-Dateinamensstamms.
const DAY_STEM_LEN: usize = 10;

/// Länge eines `YYYY-MM`-Präfixes eines Tagesdatums.
const MONTH_PREFIX_LEN: usize = 7;

/// Frontmatter-Schlüssel im `extra`-Escape-Hatch der Tages-/Rollup-Datei.
const AGENT_ID_KEY: &str = "agent_id";
const DATE_KEY: &str = "date";
const MONTH_KEY: &str = "month";
const ENTRY_COUNT_KEY: &str = "entry_count";

/// Formatiert einen Zeitstempel als `YYYY-MM-DD` (Name der Tagesdatei).
fn day_key(at: Timestamp) -> String {
    at.strftime("%Y-%m-%d").to_string()
}

/// Baut die stabile Artefakt-ID einer Diary-Datei, exakt im Format, das
/// `KnowledgeIndex::rebuild` beim Einlesen aus dem Pfad ableitet
/// (`diary/<agent-id>/<local-suffix>`).
fn diary_artifact_id(agent_id: &AgentId, local_suffix: &str) -> ArtifactId {
    ArtifactId::new(format!("diary/{}/{local_suffix}", agent_id.as_str()))
}

/// Liest den bisherigen `entry_count` aus der Frontmatter, `0` falls fehlend.
fn entry_count(frontmatter: &Frontmatter) -> u64 {
    frontmatter
        .extra
        .get(ENTRY_COUNT_KEY)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

/// Hängt einen [`DiaryEntry`] an die Tagesdatei seines Halters an.
///
/// # Beschreibung
/// Diary-Dateien sind append-only (§3.1): bestehende Einträge werden nie
/// verändert, es wird nur ein neuer `### HH:MM:SS — <trigger>`-Abschnitt an
/// den bestehenden Body angehängt. Existiert für den Tag von
/// `entry.recorded_at` noch keine Datei, wird eine neue mit frischer
/// Frontmatter angelegt. Die Frontmatter trägt `agent_id`, `date` und einen
/// mitgeführten `entry_count` im `extra`-Escape-Hatch von [`Frontmatter`] —
/// bewusst kein eigenes Diary-Frontmatter-Schema neben dem kanonischen aus
/// §1.2. Persistiert wird ausschließlich über
/// [`crate::store::KnowledgeStore::write_artifact`], also über denselben
/// atomaren Temp-Write-plus-Rename wie jede andere Surface.
///
/// Der Eintrag erhält die Herkunft, an die `store` gebunden ist
/// ([`KnowledgeStore::write_origin`]); nachgeahmte Metadatenzeilen im Text
/// werden entfernt. Bei bekannter Herkunft werden zudem Zeilen eingerückt, die
/// wie ein Eintragskopf oder eine Rollup-Tagesüberschrift aussehen.
///
/// # Argumente
/// - `store` (`&KnowledgeStore`): der Wissensspeicher, unter dem
///   `diary/<agent-id>/<YYYY-MM-DD>.md` liegt.
/// - `entry` (`&DiaryEntry`): der anzuhängende Eintrag.
///
/// # Rückgabe
/// Das vollständige, nach dem Anhängen persistierte [`KnowledgeArtifact`] der
/// Tagesdatei, wie [`read_day`] ohne Metadatenzeilen.
///
/// # Fehler
/// - [`crate::error::KnowledgeError::Io`]\: Lese-/Schreib-/Rename-Fehler,
///   `TimedOut`, wenn die Tagessperre nicht rechtzeitig frei wird.
/// - [`crate::error::KnowledgeError::MalformedFrontmatter`] /
///   [`crate::error::KnowledgeError::Frontmatter`]: eine bestehende
///   Tagesdatei ließ sich nicht als gültiges Frontmatter-Dokument parsen.
///
/// # Nebenläufigkeit
/// Der Read-Modify-Write-Zyklus läuft unter [`KnowledgeLock`] auf der
/// Tagesdatei; gleichzeitige `append`-Aufrufe (auch aus anderen Prozessen)
/// verlieren keinen Eintrag. Die Sperre ist nicht wiedereintrittsfähig.
///
/// # Examples
/// ```rust,no_run
/// use harw_knowledge::diary::{DiaryEntry, DiaryTrigger, append};
/// use harw_knowledge::{AgentId, KnowledgeStore, VisibilityScope};
///
/// let store = KnowledgeStore::new(std::path::Path::new("/tmp/knowledge"));
/// let entry = DiaryEntry {
///     agent_id: AgentId::new("agent-1"),
///     recorded_at: jiff::Timestamp::now(),
///     trigger: DiaryTrigger::EndOfSession,
///     visibility: VisibilityScope::SelfOnly,
///     body: "Session abgeschlossen.".to_owned(),
/// };
/// let _artifact = append(&store, &entry)?;
/// # Ok::<(), harw_knowledge::KnowledgeError>(())
/// ```
pub fn append(store: &KnowledgeStore, entry: &DiaryEntry) -> KnowledgeResult<KnowledgeArtifact> {
    validate_agent_id(&entry.agent_id)?;
    let date = day_key(entry.recorded_at);
    let path = store.diary_path(&entry.agent_id, &date);
    let id = diary_artifact_id(&entry.agent_id, &date);
    let origin = store.write_origin();
    let mut text = strip_reserved_lines(&entry.body);
    if !origin.is_unknown() {
        text = indent_structure_lines(&text);
    }
    let _lock = KnowledgeLock::for_target(&path)?;

    let mut artifact = if path.is_file() {
        // Roh gelesen: sonst gingen die Labels früherer Einträge verloren.
        store.read_artifact_raw(&path, id, ArtifactKind::DiaryEntry)?
    } else {
        let frontmatter = Frontmatter::new(
            entry.agent_id.clone(),
            entry.visibility.clone(),
            entry.recorded_at,
        );
        KnowledgeArtifact::new(id, ArtifactKind::DiaryEntry, frontmatter, String::new())
    };

    verify_day_owner(&artifact, &entry.agent_id, &date)?;
    if artifact.frontmatter.visibility != entry.visibility {
        return Err(invalid_input("diary visibility changed within a day".into()));
    }
    let next_count = entry_count(&artifact.frontmatter).checked_add(1)
        .ok_or_else(|| invalid_input("diary count overflow".into()))?;
    let labelled = !origin.is_unknown() || artifact.body.contains(ORIGIN_LINE_RESERVED);
    if labelled && !artifact.body.is_empty() && !artifact.body.ends_with('\n') {
        // Von Hand gekürzte Datei: der neue Kopf muss eine eigene Zeile sein,
        // sonst zählte der Eintrag zur Herkunft des vorigen.
        artifact.body.push('\n');
    }
    artifact.body.push_str(&render_entry(
        entry.recorded_at,
        entry.trigger,
        origin,
        &text,
    ));
    artifact.body.push('\n');
    artifact.frontmatter.touch(entry.recorded_at);
    artifact.frontmatter.extra.insert(
        AGENT_ID_KEY.to_owned(),
        serde_json::Value::String(entry.agent_id.as_str().to_owned()),
    );
    artifact
        .frontmatter
        .extra
        .insert(DATE_KEY.to_owned(), serde_json::Value::String(date.clone()));
    artifact.frontmatter.extra.insert(
        ENTRY_COUNT_KEY.to_owned(),
        serde_json::Value::from(next_count),
    );

    store.write_artifact(&path, &artifact)?;
    // Erst nach dem kanonischen Markdown: scheitert dieser Schritt, passt die
    // Seitendatei nicht mehr zum `entry_count` und `read_day_entries` fällt
    // auf das Markdown zurück — es geht nichts verloren.
    append_record(
        &store.diary_log_path(&entry.agent_id, &date),
        &DiaryRecord {
            recorded_at: entry.recorded_at,
            trigger: entry.trigger,
            text,
            origin: origin.clone(),
        },
    )?;
    artifact.body = without_origin_lines(artifact.body);
    Ok(artifact)
}

/// Hängt eine JSON-Zeile an eine `.jsonl`-Seitendatei an.
fn append_record(path: &Path, record: &DiaryRecord) -> KnowledgeResult<()> {
    use std::io::Write;

    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    let mut file = open_diary_append(path)?;
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Only affects creation of new sidecars; existing files are not silently
/// chmod'ed. The local density reader separately refuses legacy sidecars
/// with non-private permissions or unverified descriptor custody.
fn open_diary_append(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Liest einen Diary-Tag strukturiert.
///
/// # Beschreibung
/// Bevorzugt die `.jsonl`-Seitendatei; sie gilt nur, wenn ihre Zeilenzahl
/// dem `entry_count` der Markdown-Datei entspricht und jede Zeile gültig ist.
/// Sonst werden die `### HH:MM:SS — <trigger>`-Abschnitte des Markdowns
/// zurückgeparst (Altbestand); ein unbekannter Trigger wird dabei zu
/// [`DiaryTrigger::Manual`]. Reiner Lesezugriff.
///
/// # Rückgabe
/// `None`, wenn es für den Tag keine Markdown-Datei gibt.
///
/// # Fehler
/// Wie [`read_day`].
pub fn read_day_entries(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    date: &str,
) -> KnowledgeResult<Option<DiaryDay>> {
    let Some(artifact) = read_day_raw(store, agent_id, date)? else {
        return Ok(None);
    };
    let expected = entry_count(&artifact.frontmatter);
    let structured = read_records(&store.diary_log_path(agent_id, date))
        .filter(|records| records.len() as u64 == expected && expected > 0)
        .filter(|records| {
            let mut canonical = String::new();
            for record in records {
                if day_key(record.recorded_at) != date {
                    return false;
                }
                canonical.push_str(&render_entry(record.recorded_at, record.trigger, &record.origin, &record.text));
                canonical.push('\n');
            }
            canonical.trim_end_matches('\n') == artifact.body.trim_end_matches('\n')
        });
    let (entries, structured) = match structured {
        Some(records) => (records, true),
        None => (parse_markdown_entries(date, &artifact), false),
    };
    Ok(Some(DiaryDay {
        agent_id: agent_id.clone(),
        date: date.to_owned(),
        visibility: artifact.frontmatter.visibility.clone(),
        entries,
        structured,
    }))
}

/// Wie [`read_day_entries`], aber nur mit Einträgen, deren Herkunft `filter`
/// zulässt.
///
/// # Rückgabe
/// `None`, wenn es den Tag nicht gibt oder kein Eintrag sichtbar ist; beides
/// ist nicht unterscheidbar. Eine nicht lesbare Frontmatter zählt ebenso,
/// solange unbekannte Herkunft nicht erlaubt ist.
///
/// # Fehler
/// Sonst wie [`read_day_entries`].
pub fn read_day_entries_from_origins(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    date: &str,
    filter: &OriginFilter,
) -> KnowledgeResult<Option<DiaryDay>> {
    let day = hide_unverifiable_origin(read_day_entries(store, agent_id, date), filter)?;
    if filter.is_unrestricted() {
        return Ok(day);
    }
    Ok(day.and_then(|mut day| {
        day.entries.retain(|entry| filter.allows(&entry.origin));
        (!day.entries.is_empty()).then_some(day)
    }))
}

/// Liest alle Zeilen einer `.jsonl`-Seitendatei; `None` bei fehlender Datei
/// oder irgendeiner ungültigen Zeile (dann gilt das Markdown).
fn read_records(path: &Path) -> Option<Vec<DiaryRecord>> {
    let content = std::fs::read_to_string(path).ok()?;
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<DiaryRecord>(line).ok())
        .collect()
}

/// Zerlegt einen rohen Tages-Body in `### HH:MM:SS — <trigger>`-Einträge.
fn parse_markdown_entries(date: &str, artifact: &KnowledgeArtifact) -> Vec<DiaryRecord> {
    split_sections(&artifact.body)
        .into_iter()
        .filter_map(|section| {
            let (time, trigger) = section.header?;
            let recorded_at = format!("{date}T{}Z", time.trim())
                .parse::<Timestamp>()
                .unwrap_or(artifact.frontmatter.created_at);
            let mut text = String::new();
            for raw in section.lines.into_iter().skip(1) {
                let line = line_content(raw);
                if !text.is_empty() || !line.trim().is_empty() {
                    text.push_str(line);
                    text.push('\n');
                }
            }
            Some(DiaryRecord {
                recorded_at,
                trigger: DiaryTrigger::from_label(trigger).unwrap_or(DiaryTrigger::Manual),
                text: text.trim_end().to_owned(),
                origin: section.origin,
            })
        })
        .collect()
}

/// Liest die Tagesdatei eines Agenten, falls vorhanden.
///
/// # Beschreibung
/// Reiner Lesezugriff mit demselben Ergebnis wie
/// [`crate::store::KnowledgeStore::read_artifact`] (ohne Metadatenzeilen);
/// erzeugt oder verändert nichts. Ein noch nicht begonnener Diary-Tag ist ein
/// gültiger, erwarteter Zustand und wird daher als `Ok(None)` gemeldet, nicht
/// als Fehler.
///
/// # Argumente
/// - `store` (`&KnowledgeStore`): der Wissensspeicher.
/// - `agent_id` (`&AgentId`): der Halter, dessen Diary gelesen wird.
/// - `date` (`&str`): Datum im Format `YYYY-MM-DD`.
///
/// # Rückgabe
/// `Some(artifact)`, wenn der Tag existiert, sonst `None`.
///
/// # Fehler
/// [`crate::error::KnowledgeError::Io`] auf Lesefehler,
/// [`crate::error::KnowledgeError::MalformedFrontmatter`] /
/// [`crate::error::KnowledgeError::Frontmatter`] auf einen kaputten Fence
/// bzw. YAML-Fehler.
///
/// # Nebenläufigkeit
/// Reiner Lesezugriff, sicher aus mehreren Threads parallel aufrufbar.
///
/// # Examples
/// ```rust,no_run
/// use harw_knowledge::diary::read_day;
/// use harw_knowledge::{AgentId, KnowledgeStore};
///
/// let store = KnowledgeStore::new(std::path::Path::new("/tmp/knowledge"));
/// let _day = read_day(&store, &AgentId::new("agent-1"), "2026-09-21")?;
/// # Ok::<(), harw_knowledge::KnowledgeError>(())
/// ```
pub fn read_day(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    date: &str,
) -> KnowledgeResult<Option<KnowledgeArtifact>> {
    let day = read_day_raw(store, agent_id, date)?;
    Ok(day.map(|mut artifact| {
        artifact.body = without_origin_lines(artifact.body);
        artifact
    }))
}

/// [`read_day`] mit dem Body, wie er gespeichert ist, einschließlich der
/// Metadatenzeilen.
fn verify_day_owner(artifact: &KnowledgeArtifact, agent: &AgentId, date: &str) -> KnowledgeResult<()> {
    if &artifact.frontmatter.author_agent_id != agent {
        return Err(invalid_input("diary author mismatch".into()));
    }
    for (key, expected) in [(AGENT_ID_KEY, agent.as_str()), (DATE_KEY, date)] {
        if let Some(value) = artifact.frontmatter.extra.get(key)
            && value.as_str() != Some(expected)
        {
            return Err(invalid_input("diary owner or date mismatch".into()));
        }
    }
    Ok(())
}

fn read_day_raw(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    date: &str,
) -> KnowledgeResult<Option<KnowledgeArtifact>> {
    validate_agent_id(agent_id)?;
    if date.len() != 10 || date.parse::<jiff::civil::Date>().is_err() {
        return Err(invalid_input("invalid diary day".into()));
    }
    let path = store.diary_path(agent_id, date);
    if !path.is_file() {
        return Ok(None);
    }
    let id = diary_artifact_id(agent_id, date);
    let artifact = store.read_artifact_raw(&path, id, ArtifactKind::DiaryEntry)?;
    verify_day_owner(&artifact, agent_id, date)?;
    Ok(Some(artifact))
}

/// Ergebnis eines `gc`-Laufs: welche Tagesdateien in welche Monats-Rollups
/// eingegangen sind (§3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiaryGcReport {
    /// Der Halter, für den aufgeräumt wurde.
    pub agent_id: AgentId,
    /// Tagesdateien (`YYYY-MM-DD`), die in ein Rollup übernommen und danach
    /// entfernt wurden, in aufsteigender Reihenfolge.
    pub rolled_up_days: Vec<String>,
    /// Monatliche Rollup-Dateien (`YYYY-MM`), die dabei angelegt oder erweitert wurden.
    pub touched_months: Vec<String>,
}

/// Komprimiert Diary-Tagesdateien, die älter als `retention_days` sind, in
/// monatliche Rollup-Dateien, statt sie zu löschen.
///
/// # Beschreibung
/// Implementiert §3.3: Tagesdateien in `diary/<agent-id>/`, deren
/// `YYYY-MM-DD`-Dateiname strikt vor `now - retention_days` liegt, werden
/// unter einer eigenen `## <date>`-Zwischenüberschrift an
/// `diary/<agent-id>/rollup/<YYYY-MM>.md` angehängt (mehrere aufgeräumte Tage
/// desselben Monats landen additiv in derselben Rollup-Datei), sodass nichts
/// Durables verloren geht, das Tagesverzeichnis aber nicht unbeschränkt
/// wächst. Erst nach erfolgreichem Rollup-Schreiben wird die
/// Quell-Tagesdatei entfernt. Die Rollup-Datei führt ihrerseits einen
/// kumulierten `entry_count` fort. Nur direkte Kinder von
/// `diary/<agent-id>/` werden als Tagesdateien betrachtet, sodass das
/// `rollup/`-Unterverzeichnis selbst nie erneut aufgeräumt wird.
///
/// # Argumente
/// - `store` (`&KnowledgeStore`): der Wissensspeicher.
/// - `agent_id` (`&AgentId`): der Halter, dessen Diary aufgeräumt wird.
/// - `now` (`Timestamp`): Referenzzeitpunkt für die Aufbewahrungsgrenze.
/// - `retention_days` (`i64`): Aufbewahrungsfenster in Tagen; negative Werte
///   werden auf `0` geklemmt (alles vorhandene wird sofort rollup-fähig).
///
/// # Rückgabe
/// Ein [`DiaryGcReport`] mit den verschobenen Tagen und berührten Monaten.
/// Ein fehlendes Agenten-Verzeichnis liefert einen leeren Report.
///
/// # Fehler
/// - [`crate::error::KnowledgeError::Time`]: die Cutoff-Berechnung hat den
///   von `jiff` darstellbaren Zeitbereich überschritten.
/// - [`crate::error::KnowledgeError::Io`]\: Lese-/Schreib-/Löschfehler.
/// - [`crate::error::KnowledgeError::MalformedFrontmatter`] /
///   [`crate::error::KnowledgeError::Frontmatter`]: eine Tages- oder
///   Rollup-Datei ließ sich nicht parsen.
///
/// # Panics
/// Keine.
///
/// # Nebenläufigkeit
/// Jeder Tag wird unter [`KnowledgeLock`] auf Tages- und Rollup-Datei
/// übernommen (Reihenfolge Tag → Rollup); parallele `append`-/`gc`-Aufrufe
/// sind damit sicher.
///
/// # Examples
/// ```rust,no_run
/// use harw_knowledge::diary::{DEFAULT_DIARY_RETENTION_DAYS, gc};
/// use harw_knowledge::{AgentId, KnowledgeStore};
///
/// let store = KnowledgeStore::new(std::path::Path::new("/tmp/knowledge"));
/// let _report = gc(
///     &store,
///     &AgentId::new("agent-1"),
///     jiff::Timestamp::now(),
///     DEFAULT_DIARY_RETENTION_DAYS,
/// )?;
/// # Ok::<(), harw_knowledge::KnowledgeError>(())
/// ```
pub fn gc(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    now: Timestamp,
    retention_days: i64,
) -> KnowledgeResult<DiaryGcReport> {
    validate_agent_id(agent_id)?;
    let retention_days = retention_days.max(0);
    let cutoff_span = SignedDuration::from_secs(retention_days.saturating_mul(86_400));
    let cutoff = now.checked_sub(cutoff_span)?;
    let cutoff_date = day_key(cutoff);

    let agent_dir = store.root().join("diary").join(agent_id.as_str());
    let mut report = DiaryGcReport {
        agent_id: agent_id.clone(),
        rolled_up_days: Vec::new(),
        touched_months: Vec::new(),
    };

    if !agent_dir.is_dir() {
        return Ok(report);
    }

    let mut eligible: Vec<(String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(&agent_dir)? {
        let entry = entry?;
        let path = entry.path();
        let is_day_file = path.is_file() && path.extension().is_some_and(|ext| ext == "md");
        if !is_day_file {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if is_day_key(stem) && stem.parse::<jiff::civil::Date>().is_ok()
            && stem < cutoff_date.as_str()
        {
            eligible.push((stem.to_owned(), path));
        }
    }
    // Chronological order, so a monthly rollup accumulates its days in the
    // order they originally happened rather than directory-listing order.
    eligible.sort();

    for (date, path) in eligible {
        let year_month = date[..MONTH_PREFIX_LEN].to_owned();
        let rollup_path = store.diary_rollup_path(agent_id, &year_month);
        // Sperrreihenfolge Tag → Rollup; `append` hält nur die Tagessperre.
        let _day_lock = KnowledgeLock::for_target(&path)?;
        let _rollup_lock = KnowledgeLock::for_target(&rollup_path)?;
        if !path.is_file() {
            // Ein paralleler `gc` hat den Tag inzwischen übernommen.
            continue;
        }
        roll_day_into_month(
            store,
            agent_id,
            &date,
            &year_month,
            &path,
            &rollup_path,
            now,
        )?;
        let day_log = store.diary_log_path(agent_id, &date);
        if day_log.is_file() {
            let lines = std::fs::read_to_string(&day_log)?;
            append_raw(&store.diary_rollup_log_path(agent_id, &year_month), &lines)?;
        }
        std::fs::remove_file(&path)?;
        if day_log.is_file() {
            std::fs::remove_file(&day_log)?;
        }

        report.rolled_up_days.push(date);
        if !report.touched_months.contains(&year_month) {
            report.touched_months.push(year_month);
        }
    }

    Ok(report)
}

/// Hängt rohe `.jsonl`-Zeilen an eine Seitendatei an (Rollup).
fn append_raw(path: &Path, lines: &str) -> KnowledgeResult<()> {
    use std::io::Write;

    if lines.trim().is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = open_diary_append(path)?;
    file.write_all(lines.as_bytes())?;
    if !lines.ends_with('\n') {
        file.write_all(b"\n")?;
    }
    file.sync_all()?;
    Ok(())
}

/// Hängt eine einzelne Tagesdatei an ihre monatliche Rollup-Datei an.
///
/// Reine Hilfsfunktion für [`gc`]; entfernt die Quelldatei nicht selbst — das
/// bleibt Sache des Aufrufers, damit eine fehlgeschlagene Rollup-Schreibung
/// nie eine Tagesdatei verliert, ohne dass ihr Inhalt bereits durable ist.
fn roll_day_into_month(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    date: &str,
    year_month: &str,
    day_path: &Path,
    rollup_path: &Path,
    now: Timestamp,
) -> KnowledgeResult<()> {
    let day_content = std::fs::read_to_string(day_path)?;
    let (day_frontmatter, day_body) = parse_frontmatter(&day_content)?;
    // A rollup is one artifact with one visibility. It must not re-label
    // a day belonging to another author or expose an operator-only day
    // under an earlier grant. Legacy day metadata is checked as elsewhere.
    if &day_frontmatter.author_agent_id != agent_id
        || day_frontmatter.extra.get(AGENT_ID_KEY)
            .is_some_and(|value| value.as_str() != Some(agent_id.as_str()))
        || day_frontmatter.extra.get(DATE_KEY)
            .is_some_and(|value| value.as_str() != Some(date))
    {
        return Err(invalid_input("diary rollup source owner or date mismatch".into()));
    }
    let day_entry_count = entry_count(&day_frontmatter).max(1);

    let mut rollup = if rollup_path.is_file() {
        let existing = std::fs::read_to_string(rollup_path)?;
        let (frontmatter, body) = parse_frontmatter(&existing)?;
        if &frontmatter.author_agent_id != agent_id
            || frontmatter.visibility != day_frontmatter.visibility
            || frontmatter.extra.get(AGENT_ID_KEY)
                .is_some_and(|value| value.as_str() != Some(agent_id.as_str()))
            || frontmatter.extra.get(MONTH_KEY)
                .is_some_and(|value| value.as_str() != Some(year_month))
        {
            // Keep the source day unchanged; never widen or silently
            // intersect its permissions just to satisfy retention.
            return Err(invalid_input("diary rollup visibility or owner mismatch".into()));
        }
        KnowledgeArtifact::new(
            diary_artifact_id(agent_id, &format!("rollup/{year_month}")),
            ArtifactKind::DiaryEntry,
            frontmatter,
            body,
        )
    } else {
        let frontmatter =
            Frontmatter::new(agent_id.clone(), day_frontmatter.visibility.clone(), now);
        KnowledgeArtifact::new(
            diary_artifact_id(agent_id, &format!("rollup/{year_month}")),
            ArtifactKind::DiaryEntry,
            frontmatter,
            String::new(),
        )
    };

    rollup.body.push_str(&format!("## {date}\n\n"));
    rollup.body.push_str(&day_body);
    if !day_body.ends_with('\n') {
        rollup.body.push('\n');
    }

    let accumulated = entry_count(&rollup.frontmatter) + day_entry_count;
    rollup.frontmatter.touch(now);
    rollup.frontmatter.extra.insert(
        AGENT_ID_KEY.to_owned(),
        serde_json::Value::String(agent_id.as_str().to_owned()),
    );
    rollup.frontmatter.extra.insert(
        MONTH_KEY.to_owned(),
        serde_json::Value::String(year_month.to_owned()),
    );
    rollup.frontmatter.extra.insert(
        ENTRY_COUNT_KEY.to_owned(),
        serde_json::Value::from(accumulated),
    );

    store.write_artifact(rollup_path, &rollup)
}

/// Obergrenze eines automatischen Eintrags ([`record`]) in Bytes; längere
/// Texte werden zeichensicher gekürzt und mit `…` markiert.
pub const MAX_AUTOMATIC_ENTRY_BYTES: usize = 4 * 1024;

/// Prüft, dass eine Agent-Id als einzelne Pfadkomponente taugt
/// (`diary/<agent-id>/…`).
///
/// # Fehler
/// [`crate::error::KnowledgeError::Io`] mit `InvalidInput` für leere Ids,
/// `.`/`..`, Pfadtrenner oder Steuerzeichen.
pub fn validate_agent_id(agent_id: &AgentId) -> KnowledgeResult<()> {
    let raw = agent_id.as_str();
    let unsafe_id = raw.trim().is_empty()
        || raw == "."
        || raw == ".."
        || raw.chars().any(|c| c == '/' || c == '\\' || c.is_control());
    if unsafe_id {
        return Err(invalid_input(format!("ungültige Agent-Id '{raw}'")));
    }
    Ok(())
}

fn invalid_input(detail: String) -> crate::error::KnowledgeError {
    crate::error::KnowledgeError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        detail,
    ))
}

/// Kürzt `text` zeichensicher auf höchstens `max_bytes` Bytes (inklusive
/// der `…`-Markierung).
#[must_use]
pub fn truncate_entry_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    const MARK: &str = "…";
    let mut end = max_bytes.saturating_sub(MARK.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{MARK}", text[..end].trim_end())
}

/// Schreibt einen automatischen Diary-Eintrag (Compaction, Sitzungsende,
/// Traum-Reflexion).
///
/// # Beschreibung
/// Gemeinsamer Schreibweg der Automatik (Plan D3): trimmt `text`, kürzt ihn
/// auf [`MAX_AUTOMATIC_ENTRY_BYTES`] und hängt ihn über [`append`] mit
/// Sichtbarkeit `OperatorOnly` an das Tagebuch von `agent_id` an — der
/// Operator liest es mit `/diary`, der Agent selbst nur über das
/// Lese-Werkzeug `diary.read`, das die Agent-Id statt der Sichtbarkeit
/// prüft.
///
/// # Fehler
/// - [`crate::error::KnowledgeError::Io`] mit `InvalidInput`: leerer Text
///   oder ungültige Agent-Id ([`validate_agent_id`]).
/// - alle Fehler von [`append`].
pub fn record(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    trigger: DiaryTrigger,
    text: &str,
    now: Timestamp,
) -> KnowledgeResult<KnowledgeArtifact> {
    validate_agent_id(agent_id)?;
    let text = text.trim();
    if text.is_empty() {
        return Err(invalid_input(format!(
            "leerer Diary-Eintrag ({})",
            trigger.label()
        )));
    }
    append(
        store,
        &DiaryEntry {
            agent_id: agent_id.clone(),
            recorded_at: now,
            trigger,
            visibility: VisibilityScope::OperatorOnly,
            body: truncate_entry_text(text, MAX_AUTOMATIC_ENTRY_BYTES),
        },
    )
}

/// Target used only when the reflection has no explicit agent.
pub const DEFAULT_REFLECTION_AGENT: &str = "root";

/// Resolve an explicit target without rewriting malformed input.
///
/// # Errors
/// Invalid or noncanonical agent identifiers are rejected.
pub fn reflection_agent(target: Option<&str>) -> KnowledgeResult<AgentId> {
    let raw = target.unwrap_or(DEFAULT_REFLECTION_AGENT);
    if raw.trim() != raw {
        return Err(invalid_input("noncanonical reflection agent".into()));
    }
    let agent = AgentId::new(raw);
    validate_agent_id(&agent)?;
    Ok(agent)
}

/// Persist the exact reviewed proposal with producer digest and suggestion id
/// in both canonical Markdown and the structured record. A partial write
/// leaves the owning review in Applying, never eligible for automatic retry.
///
/// # Errors
/// Refuses a non-reflection, invalid agent or inconsistent destination.
pub fn record_reviewed_reflection(
    claim: &crate::dream::DreamReviewClaim<'_>,
    now: Timestamp,
) -> KnowledgeResult<AgentId> {
    let proposal = claim.suggestion();
    if proposal.kind != crate::dream::DreamSuggestionKind::DiaryReflection {
        return Err(invalid_input("expected diary reflection".into()));
    }
    let store = claim.store();
    let agent = reflection_agent(proposal.target.as_deref())?;
    let body = indent_structure_lines(&strip_reserved_lines(proposal.text.trim()));
    let text = format!("[{}]\n{body}", claim.source());
    if body.trim().is_empty() || text.len() > MAX_AUTOMATIC_ENTRY_BYTES {
        return Err(invalid_input("reflection missing or too long for provenance".into()));
    }
    claim.take_diary_attempt()?;
    record_dream_reflection(store, &agent, &text, now)?;
    let day = read_day_entries(store, &agent, &day_key(now))?
        .ok_or_else(|| invalid_input("missing reflection".into()))?;
    if !day.structured || !day.entries.iter().any(|item| {
        item.recorded_at == now && item.trigger == DiaryTrigger::DreamReflection
            && item.text == text && &item.origin == store.write_origin()
    }) {
        return Err(invalid_input("reflection not durably confirmed".into()));
    }
    claim.confirm_diary();
    Ok(agent)
}

/// Schreib-API für die Traum-Reflexion (D5): [`record`] mit
/// [`DiaryTrigger::DreamReflection`].
///
/// # Fehler
/// Wie [`record`].
pub fn record_dream_reflection(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    text: &str,
    now: Timestamp,
) -> KnowledgeResult<KnowledgeArtifact> {
    record(store, agent_id, DiaryTrigger::DreamReflection, text, now)
}

/// Alle Agenten mit einem Diary-Verzeichnis, sortiert.
///
/// # Fehler
/// [`crate::error::KnowledgeError::Io`] beim Auflisten; ein fehlendes
/// `diary/`-Verzeichnis ergibt eine leere Liste.
pub fn list_agents(store: &KnowledgeStore) -> KnowledgeResult<Vec<AgentId>> {
    let dir = store.root().join("diary");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut agents = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            let agent = AgentId::new(name);
            if validate_agent_id(&agent).is_ok() {
                agents.push(agent);
            }
        }
    }
    agents.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    Ok(agents)
}

/// Alle Tagesdaten (`YYYY-MM-DD`) eines Agenten, aufsteigend. Aufgeräumte
/// Tage (Rollup) zählen nicht dazu.
///
/// # Fehler
/// [`crate::error::KnowledgeError::Io`] beim Auflisten.
pub fn list_days(store: &KnowledgeStore, agent_id: &AgentId) -> KnowledgeResult<Vec<String>> {
    validate_agent_id(agent_id)?;
    let dir = store.root().join("diary").join(agent_id.as_str());
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut days = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        let is_day = path.is_file() && path.extension().is_some_and(|ext| ext == "md");
        if !is_day {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
            && is_day_key(stem)
        {
            days.push(stem.to_owned());
        }
    }
    days.sort();
    Ok(days)
}

/// `true` für ein wohlgeformtes `YYYY-MM-DD` aus Ziffern.
#[must_use]
pub fn is_day_key(raw: &str) -> bool {
    raw.len() == DAY_STEM_LEN
        && raw.char_indices().all(|(index, c)| match index {
            4 | 7 => c == '-',
            _ => c.is_ascii_digit(),
        })
}

/// Liest alle Tage eines Agenten im Bereich `from..=to` strukturiert
/// ([`read_day_entries`]), aufsteigend.
///
/// # Beschreibung
/// Reiner Lesezugriff; prüft keine Sichtbarkeit — das ist Sache des
/// Aufrufers (`DiaryDay::visibility`). Aufgeräumte Tage (Rollup) sind nicht
/// enthalten.
///
/// # Fehler
/// - `InvalidInput`, wenn `from`/`to` kein `YYYY-MM-DD` ist oder die
///   Agent-Id ungültig ist.
/// - wie [`read_day_entries`].
pub fn read_range(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    from: &str,
    to: &str,
) -> KnowledgeResult<Vec<DiaryDay>> {
    let mut days = Vec::new();
    for date in days_in_range(store, agent_id, from, to)? {
        if let Some(day) = read_day_entries(store, agent_id, &date)? {
            days.push(day);
        }
    }
    Ok(days)
}

/// Wie [`read_range`], aber je Tag über [`read_day_entries_from_origins`];
/// Tage ohne sichtbaren Eintrag fehlen.
///
/// # Fehler
/// - `InvalidInput` wie [`read_range`].
/// - wie [`read_day_entries_from_origins`].
pub fn read_range_from_origins(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    from: &str,
    to: &str,
    filter: &OriginFilter,
) -> KnowledgeResult<Vec<DiaryDay>> {
    let mut days = Vec::new();
    for date in days_in_range(store, agent_id, from, to)? {
        if let Some(day) = read_day_entries_from_origins(store, agent_id, &date, filter)? {
            days.push(day);
        }
    }
    Ok(days)
}

/// Prüft die Grenzen und liefert die vorhandenen Tage in `from..=to`.
fn days_in_range(
    store: &KnowledgeStore,
    agent_id: &AgentId,
    from: &str,
    to: &str,
) -> KnowledgeResult<Vec<String>> {
    for bound in [from, to] {
        if !is_day_key(bound) {
            return Err(invalid_input(format!(
                "ungültiges Datum '{bound}' (YYYY-MM-DD)"
            )));
        }
    }
    let mut days = list_days(store, agent_id)?;
    days.retain(|date| date.as_str() >= from && date.as_str() <= to);
    Ok(days)
}

/// Ergebnis von [`maintain`]: ein [`DiaryGcReport`] je Agent mit Wirkung.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiaryMaintenanceReport {
    /// Angewandtes Aufbewahrungsfenster in Tagen.
    pub retention_days: i64,
    /// Nur Agenten, bei denen mindestens ein Tag aufgeräumt wurde.
    pub agents: Vec<DiaryGcReport>,
}

impl DiaryMaintenanceReport {
    /// Summe aller aufgeräumten Tage.
    #[must_use]
    pub fn rolled_up_days(&self) -> usize {
        self.agents
            .iter()
            .map(|report| report.rolled_up_days.len())
            .sum()
    }
}

/// Diary-Wartung für alle Agenten (Plan D3/D5): Tage älter als
/// `retention_days` wandern per [`gc`] in die Monats-Rollups.
///
/// # Beschreibung
/// Ruft [`gc`] für jeden Agenten aus [`list_agents`]; `retention_days`
/// stammt aus `[knowledge.diary] retention_days`
/// (Default [`DEFAULT_DIARY_RETENTION_DAYS`]). Ein Fehler bei einem Agenten
/// bricht die Wartung ab (die bereits übernommenen Tage bleiben konsistent,
/// weil [`gc`] je Tag atomar arbeitet).
///
/// # Fehler
/// Wie [`gc`] und [`list_agents`].
pub fn maintain(
    store: &KnowledgeStore,
    now: Timestamp,
    retention_days: i64,
) -> KnowledgeResult<DiaryMaintenanceReport> {
    let mut report = DiaryMaintenanceReport {
        retention_days: retention_days.max(0),
        agents: Vec::new(),
    };
    for agent in list_agents(store)? {
        let agent_report = gc(store, &agent, now, retention_days)?;
        if !agent_report.rolled_up_days.is_empty() {
            report.agents.push(agent_report);
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::{OriginProjectId, OriginProjects};
    use crate::test_support::{TestError, TestResult};

    fn temporary_root(label: &str) -> TestResult<PathBuf> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(crate::test_support::ctx("system clock is after epoch"))?
            .as_nanos();
        let root = std::env::temp_dir().join(format!("{label}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&root)
            .map_err(crate::test_support::ctx("create temporary knowledge root"))?;
        Ok(root)
    }

    fn entry(agent: &AgentId, at: Timestamp, trigger: DiaryTrigger, body: &str) -> DiaryEntry {
        DiaryEntry {
            agent_id: agent.clone(),
            recorded_at: at,
            trigger,
            visibility: VisibilityScope::SelfOnly,
            body: body.to_owned(),
        }
    }

    #[test]
    fn test_append_creates_a_day_file_with_frontmatter_and_header() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-append-new")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)
            .map_err(crate::test_support::ctx("valid timestamp"))?;

        let artifact = append(
            &store,
            &entry(&agent, at, DiaryTrigger::EndOfSession, "Erster Eintrag."),
        )
        .map_err(crate::test_support::ctx("append creates a fresh day file"))?;

        assert!(artifact.body.contains("### "));
        assert!(artifact.body.contains("end-of-session"));
        assert!(artifact.body.contains("Erster Eintrag."));
        assert_eq!(
            artifact
                .frontmatter
                .extra
                .get("entry_count")
                .and_then(|v| v.as_u64()),
            Some(1)
        );
        assert!(store.diary_path(&agent, &day_key(at)).is_file());

        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[test]
    fn test_append_is_additive_within_the_same_day_and_bumps_entry_count() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-append-additive")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");
        let morning = Timestamp::from_second(1_700_000_000)
            .map_err(crate::test_support::ctx("valid timestamp"))?;
        let evening = morning
            .checked_add(SignedDuration::from_secs(3600))
            .map_err(crate::test_support::ctx("same-day offset"))?;

        append(
            &store,
            &entry(&agent, morning, DiaryTrigger::Manual, "Erstens."),
        )
        .map_err(crate::test_support::ctx("first append"))?;
        let artifact = append(
            &store,
            &entry(&agent, evening, DiaryTrigger::Compaction, "Zweitens."),
        )
        .map_err(crate::test_support::ctx("second append"))?;

        assert!(artifact.body.contains("Erstens."));
        assert!(artifact.body.contains("Zweitens."));
        assert_eq!(
            artifact
                .frontmatter
                .extra
                .get("entry_count")
                .and_then(|v| v.as_u64()),
            Some(2)
        );

        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[test]
    fn sidecar_count_does_not_authorize_replaced_text() -> TestResult {
        let root = temporary_root("diary-substitution")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("one");
        let at = Timestamp::UNIX_EPOCH;
        append(&store, &entry(&agent, at, DiaryTrigger::Manual, "original"))?;
        let path = store.diary_log_path(&agent, &day_key(at));
        let content = std::fs::read_to_string(&path)?;
        std::fs::write(path, content.replace("original", "substituted"))?;
        let day = read_day_entries(&store, &agent, &day_key(at))?
            .ok_or(TestError::Missing("day"))?;
        assert!(!day.structured);
        assert_eq!(day.entries[0].text, "original");
        assert!(read_day_entries(&store, &agent, "../outside").is_err());
        assert!(read_day_entries(&store, &AgentId::new("../one"), &day_key(at)).is_err());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_read_day_entries_prefers_the_structured_side_file() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-structured")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)
            .map_err(crate::test_support::ctx("valid timestamp"))?;
        // Ein Text, der wie ein Markdown-Eintragskopf aussieht, zerlegt nur
        // das Rückparsen — die Seitendatei bleibt exakt.
        let tricky = "Erstens.\n### 00:00:00 — manual\nkein Kopf";
        append(&store, &entry(&agent, at, DiaryTrigger::Compaction, tricky))?;
        let day = read_day_entries(&store, &agent, &day_key(at))?
            .ok_or(TestError::Missing("day exists"))?;
        assert!(day.structured);
        assert_eq!(day.visibility, VisibilityScope::SelfOnly);
        assert_eq!(
            day.entries,
            vec![DiaryRecord {
                recorded_at: at,
                trigger: DiaryTrigger::Compaction,
                text: tricky.to_owned(),
                origin: KnowledgeOrigin::Unknown,
            }]
        );
        let line = std::fs::read_to_string(store.diary_log_path(&agent, &day_key(at)))?;
        assert!(line.contains("\"trigger\":\"compaction\""), "{line}");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_read_day_entries_falls_back_to_markdown_for_legacy_days() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-legacy")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)
            .map_err(crate::test_support::ctx("valid timestamp"))?;
        append(&store, &entry(&agent, at, DiaryTrigger::Manual, "Eins."))?;
        append(
            &store,
            &entry(&agent, at, DiaryTrigger::EndOfSession, "Zwei."),
        )?;
        // Altbestand: keine Seitendatei.
        std::fs::remove_file(store.diary_log_path(&agent, &day_key(at)))?;
        let day = read_day_entries(&store, &agent, &day_key(at))?
            .ok_or(TestError::Missing("day exists"))?;
        assert!(!day.structured);
        assert_eq!(day.entries.len(), 2);
        assert_eq!(day.entries[0].text, "Eins.");
        assert_eq!(day.entries[0].recorded_at, at);
        assert_eq!(day.entries[1].trigger, DiaryTrigger::EndOfSession);
        assert_eq!(read_day_entries(&store, &agent, "2020-01-01")?, None);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_parallel_appends_lose_no_entry() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-parallel")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)
            .map_err(crate::test_support::ctx("valid timestamp"))?;
        let handles: Vec<_> = (0..6)
            .map(|index| {
                let store = store.clone();
                let entry = entry(&agent, at, DiaryTrigger::Manual, &format!("E{index}"));
                std::thread::spawn(move || append(&store, &entry).map(|_| ()))
            })
            .collect();
        for handle in handles {
            handle
                .join()
                .map_err(|_| TestError::Unexpected("thread panicked".to_owned()))??;
        }
        let day = read_day_entries(&store, &agent, &day_key(at))?
            .ok_or(TestError::Missing("day exists"))?;
        assert!(day.structured);
        assert_eq!(day.entries.len(), 6);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_read_day_returns_none_for_a_day_that_never_happened() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-read-missing")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");

        let result = read_day(&store, &agent, "2020-01-01")
            .map_err(crate::test_support::ctx("missing day is not an error"))?;

        assert!(result.is_none());
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[test]
    fn test_read_day_returns_the_written_artifact() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-read-hit")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)
            .map_err(crate::test_support::ctx("valid timestamp"))?;
        append(
            &store,
            &entry(&agent, at, DiaryTrigger::DreamReflection, "Muster erkannt."),
        )
        .map_err(crate::test_support::ctx("append"))?;

        let day = read_day(&store, &agent, &day_key(at))
            .map_err(crate::test_support::ctx("read succeeds"))?
            .ok_or(TestError::Missing("day exists"))?;

        assert!(day.body.contains("dream-reflection"));
        assert!(day.body.contains("Muster erkannt."));
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn newly_created_diary_pair_has_private_creation_mode() -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        let root = temporary_root("diary-private-create")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("source-agent");
        let at: Timestamp = "2026-01-03T00:00:00Z".parse()?;
        append(&store, &entry(&agent, at, DiaryTrigger::Manual, "synthetic"))?;
        for path in [store.diary_path(&agent, &day_key(at)),
                     store.diary_log_path(&agent, &day_key(at))] {
            assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o077, 0);
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn rollup_must_not_relabel_a_restricted_day() -> TestResult {
        let root = temporary_root("diary-rollup-different-visibility")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("source-agent");
        let first: Timestamp = "2026-01-03T00:00:00Z".parse()?;
        let second: Timestamp = "2026-01-04T00:00:00Z".parse()?;
        let now: Timestamp = "2026-12-29T00:00:00Z".parse()?;
        let mut public = entry(&agent, first, DiaryTrigger::Manual, "allowed fixture");
        public.visibility = VisibilityScope::ExplicitlyGranted(vec![
            crate::visibility::AgentRoleRef::new("reviewer"),
        ]);
        let mut private = entry(&agent, second, DiaryTrigger::Manual, "operator only fixture");
        private.visibility = VisibilityScope::OperatorOnly;
        append(&store, &public)?;
        append(&store, &private)?;
        let second_path = store.diary_path(&agent, &day_key(second));
        let second_log = store.diary_log_path(&agent, &day_key(second));
        let before_md = std::fs::read(&second_path)?;
        let before_log = std::fs::read(&second_log)?;
        assert!(gc(&store, &agent, now, 0).is_err());
        assert_eq!(std::fs::read(&second_path)?, before_md);
        assert_eq!(std::fs::read(&second_log)?, before_log);
        let rollup = std::fs::read_to_string(store.diary_rollup_path(&agent, "2026-01"))?;
        let rollup_log = std::fs::read_to_string(store.diary_rollup_log_path(&agent, "2026-01"))?;
        assert!(rollup.contains("allowed fixture"));
        assert!(!rollup.contains("operator only fixture"));
        assert!(!rollup_log.contains("operator only fixture"));
        let (frontmatter, _) = parse_frontmatter(&rollup)?;
        assert_eq!(frontmatter.visibility, public.visibility);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_gc_rolls_up_old_days_and_removes_the_source_file() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-gc-rollup")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");
        let now =
            Timestamp::from_second(1_700_000_000).map_err(crate::test_support::ctx("valid now"))?;
        let old = now
            .checked_sub(SignedDuration::from_secs(200 * 86_400))
            .map_err(crate::test_support::ctx("far past timestamp"))?;
        append(
            &store,
            &entry(&agent, old, DiaryTrigger::EndOfSession, "Alter Eintrag."),
        )
        .map_err(crate::test_support::ctx("append old day"))?;
        let old_path = store.diary_path(&agent, &day_key(old));
        assert!(old_path.is_file());

        let report = gc(&store, &agent, now, DEFAULT_DIARY_RETENTION_DAYS)
            .map_err(crate::test_support::ctx("gc succeeds"))?;

        assert_eq!(report.rolled_up_days, vec![day_key(old)]);
        assert_eq!(report.touched_months.len(), 1);
        assert!(
            !old_path.is_file(),
            "the rolled-up day file must be removed"
        );

        let year_month = day_key(old)[..7].to_owned();
        let rollup_path = store.diary_rollup_path(&agent, &year_month);
        let rollup_content = std::fs::read_to_string(&rollup_path)
            .map_err(crate::test_support::ctx("rollup file exists"))?;
        assert!(rollup_content.contains("Alter Eintrag."));
        assert!(rollup_content.contains(&format!("## {}", day_key(old))));
        assert!(!store.diary_log_path(&agent, &day_key(old)).is_file());
        let rollup_log = std::fs::read_to_string(store.diary_rollup_log_path(&agent, &year_month))
            .map_err(crate::test_support::ctx("rollup side file exists"))?;
        assert!(rollup_log.contains("Alter Eintrag."));

        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[test]
    fn test_gc_accumulates_multiple_days_into_the_same_monthly_rollup() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-gc-accumulate")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");
        let now =
            Timestamp::from_second(1_700_000_000).map_err(crate::test_support::ctx("valid now"))?;
        let day_a = now
            .checked_sub(SignedDuration::from_secs(200 * 86_400))
            .map_err(crate::test_support::ctx("far past timestamp a"))?;
        let day_b = day_a
            .checked_add(SignedDuration::from_secs(86_400))
            .map_err(crate::test_support::ctx("far past timestamp b, same month"))?;
        append(
            &store,
            &entry(&agent, day_a, DiaryTrigger::Manual, "Tag A."),
        )
        .map_err(crate::test_support::ctx("append day a"))?;
        append(
            &store,
            &entry(&agent, day_b, DiaryTrigger::Manual, "Tag B."),
        )
        .map_err(crate::test_support::ctx("append day b"))?;

        let report = gc(&store, &agent, now, DEFAULT_DIARY_RETENTION_DAYS)
            .map_err(crate::test_support::ctx("gc succeeds"))?;

        assert_eq!(report.rolled_up_days.len(), 2);
        assert_eq!(report.touched_months.len(), 1);
        let year_month = &report.touched_months[0];
        let rollup_content = std::fs::read_to_string(store.diary_rollup_path(&agent, year_month))
            .map_err(crate::test_support::ctx("rollup exists"))?;
        assert!(rollup_content.contains("Tag A."));
        assert!(rollup_content.contains("Tag B."));
        assert_eq!(
            {
                let (frontmatter, _) = parse_frontmatter(&rollup_content)
                    .map_err(crate::test_support::ctx("parses"))?;
                frontmatter
                    .extra
                    .get("entry_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_default()
            },
            2
        );

        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[test]
    fn test_gc_leaves_recent_days_untouched() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-gc-recent")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");
        let now =
            Timestamp::from_second(1_700_000_000).map_err(crate::test_support::ctx("valid now"))?;
        append(&store, &entry(&agent, now, DiaryTrigger::Manual, "Heute."))
            .map_err(crate::test_support::ctx("append today"))?;

        let report = gc(&store, &agent, now, DEFAULT_DIARY_RETENTION_DAYS)
            .map_err(crate::test_support::ctx("gc succeeds"))?;

        assert!(report.rolled_up_days.is_empty());
        assert!(store.diary_path(&agent, &day_key(now)).is_file());

        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[test]
    fn test_gc_on_a_missing_agent_directory_is_a_no_op() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-gc-missing")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("never-wrote-anything");

        let report = gc(
            &store,
            &agent,
            Timestamp::now(),
            DEFAULT_DIARY_RETENTION_DAYS,
        )
        .map_err(crate::test_support::ctx(
            "gc on a missing directory succeeds as a no-op",
        ))?;

        assert!(report.rolled_up_days.is_empty());
        assert!(report.touched_months.is_empty());
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[test]
    fn test_record_writes_trimmed_bounded_operator_visible_entries() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-record")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("explorer");
        let now =
            Timestamp::from_second(1_700_000_000).map_err(crate::test_support::ctx("valid now"))?;
        let long = "ä".repeat(MAX_AUTOMATIC_ENTRY_BYTES);
        record(&store, &agent, DiaryTrigger::Compaction, &long, now)
            .map_err(crate::test_support::ctx("record compaction"))?;
        record_dream_reflection(&store, &agent, "  Traum  ", now)
            .map_err(crate::test_support::ctx("record reflection"))?;

        let day = read_day_entries(&store, &agent, &day_key(now))
            .map_err(crate::test_support::ctx("read day"))?
            .ok_or(TestError::Missing("day"))?;
        assert!(day.structured);
        assert_eq!(day.visibility, VisibilityScope::OperatorOnly);
        assert_eq!(day.entries.len(), 2);
        assert_eq!(day.entries[0].trigger, DiaryTrigger::Compaction);
        assert!(day.entries[0].text.len() <= MAX_AUTOMATIC_ENTRY_BYTES);
        assert!(day.entries[0].text.ends_with('…'));
        assert_eq!(day.entries[1].trigger, DiaryTrigger::DreamReflection);
        assert_eq!(day.entries[1].text, "Traum");

        assert!(record(&store, &agent, DiaryTrigger::EndOfSession, "   ", now).is_err());
        assert!(
            record(
                &store,
                &AgentId::new("../x"),
                DiaryTrigger::Manual,
                "x",
                now
            )
            .is_err()
        );
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    #[test]
    fn test_read_range_and_maintain_cover_every_agent() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-maintain")?;
        let store = KnowledgeStore::new(&root);
        let day = 86_400;
        let now = Timestamp::from_second(1_700_000_000 + 200 * day)
            .map_err(crate::test_support::ctx("valid now"))?;
        let old =
            Timestamp::from_second(1_700_000_000).map_err(crate::test_support::ctx("valid old"))?;
        let recent = Timestamp::from_second(1_700_000_000 + 199 * day)
            .map_err(crate::test_support::ctx("valid recent"))?;
        for name in ["a", "b"] {
            let agent = AgentId::new(name);
            record(&store, &agent, DiaryTrigger::Manual, "alt", old)
                .map_err(crate::test_support::ctx("old entry"))?;
            record(&store, &agent, DiaryTrigger::Manual, "neu", recent)
                .map_err(crate::test_support::ctx("recent entry"))?;
        }
        let a = AgentId::new("a");
        let all = read_range(&store, &a, "2000-01-01", "2999-12-31")
            .map_err(crate::test_support::ctx("range"))?;
        assert_eq!(all.len(), 2);
        let only_recent = read_range(&store, &a, &day_key(recent), &day_key(now))
            .map_err(crate::test_support::ctx("recent range"))?;
        assert_eq!(only_recent.len(), 1);
        assert!(read_range(&store, &a, "gestern", "heute").is_err());

        let report = maintain(&store, now, DEFAULT_DIARY_RETENTION_DAYS)
            .map_err(crate::test_support::ctx("maintain"))?;
        assert_eq!(report.agents.len(), 2);
        assert_eq!(report.rolled_up_days(), 2);
        assert_eq!(
            list_days(&store, &a).map_err(crate::test_support::ctx("days"))?,
            vec![day_key(recent)]
        );
        assert_eq!(
            list_agents(&store).map_err(crate::test_support::ctx("agents"))?,
            vec![a.clone(), AgentId::new("b")]
        );
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove temporary root"))?;
        Ok(())
    }

    const GENERAL_LINE: &str = "<!-- harw-origin: project:none -->";

    fn project_id() -> TestResult<OriginProjectId> {
        OriginProjectId::parse(&"a".repeat(32)).ok_or(TestError::Missing("project id"))
    }

    fn only_general() -> OriginFilter {
        OriginFilter {
            general: true,
            ..OriginFilter::default()
        }
    }

    fn only_project() -> TestResult<OriginFilter> {
        Ok(OriginFilter {
            projects: OriginProjects::Only([project_id()?].into()),
            ..OriginFilter::default()
        })
    }

    fn entries_of(store: &KnowledgeStore, agent: &AgentId, date: &str) -> TestResult<DiaryDay> {
        read_day_entries(store, agent, date)?.ok_or(TestError::Missing("day exists"))
    }

    #[test]
    fn test_entry_origin_is_readable_from_side_file_and_markdown() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-origin")?;
        let plain = KnowledgeStore::new(&root);
        let general = plain.clone().with_write_origin(KnowledgeOrigin::General);
        let project = KnowledgeOrigin::Project(project_id()?);
        let in_project = plain.clone().with_write_origin(project.clone());
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)?;
        let date = day_key(at);
        append(&general, &entry(&agent, at, DiaryTrigger::Manual, "Eins."))?;
        let returned = append(
            &in_project,
            &entry(&agent, at, DiaryTrigger::Compaction, "Zwei.\n\nMehr."),
        )?;

        let raw = std::fs::read_to_string(plain.diary_path(&agent, &date))?;
        assert!(raw.contains(&format!("manual\n\n{GENERAL_LINE}\n\nEins.\n")));
        let (frontmatter, _) = parse_frontmatter(&raw)?;
        assert!(frontmatter.origin().is_unknown());

        // Ohne Metadatenzeilen, wie ein Tag ohne Labels.
        let day = read_day(&plain, &agent, &date)?.ok_or(TestError::Missing("day exists"))?;
        let unlabelled = [
            entry(&agent, at, DiaryTrigger::Manual, "Eins.").render(),
            entry(&agent, at, DiaryTrigger::Compaction, "Zwei.\n\nMehr.").render(),
        ];
        assert_eq!(day.body, format!("{}\n{}\n", unlabelled[0], unlabelled[1]));
        assert_eq!(returned.body, day.body);

        let structured = entries_of(&plain, &agent, &date)?;
        assert!(structured.structured);
        std::fs::remove_file(plain.diary_log_path(&agent, &date))?;
        let parsed = entries_of(&plain, &agent, &date)?;
        assert!(!parsed.structured);
        assert_eq!(parsed.entries, structured.entries);
        assert_eq!(parsed.entries[0].origin, KnowledgeOrigin::General);
        assert_eq!(parsed.entries[1].origin, project);
        assert_eq!(parsed.entries[1].text, "Zwei.\n\nMehr.");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_unbound_append_writes_no_origin() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-origin-unbound")?;
        let store = KnowledgeStore::new(&root);
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)?;
        let plain = entry(&agent, at, DiaryTrigger::Manual, "Eins.");
        append(&store, &plain)?;
        let raw = std::fs::read_to_string(store.diary_path(&agent, &day_key(at)))?;
        assert!(raw.ends_with(&format!("---\n{}\n", plain.render())));
        let line = std::fs::read_to_string(store.diary_log_path(&agent, &day_key(at)))?;
        assert!(!line.contains("origin"), "{line}");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_mixed_day_is_filtered_per_entry() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-origin-mixed")?;
        let plain = KnowledgeStore::new(&root);
        let general = plain.clone().with_write_origin(KnowledgeOrigin::General);
        let in_project = plain
            .clone()
            .with_write_origin(KnowledgeOrigin::Project(project_id()?));
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)?;
        let date = day_key(at);
        append(&general, &entry(&agent, at, DiaryTrigger::Manual, "Offen."))?;
        append(
            &in_project,
            &entry(&agent, at, DiaryTrigger::Manual, "Geheim."),
        )?;

        let day = read_day_entries_from_origins(&plain, &agent, &date, &only_project()?)?
            .ok_or(TestError::Missing("visible day"))?;
        assert_eq!(day.entries.len(), 1);
        assert_eq!(day.entries[0].text, "Geheim.");
        let unknown = OriginFilter {
            unknown: true,
            ..OriginFilter::default()
        };
        assert_eq!(
            read_day_entries_from_origins(&plain, &agent, &date, &unknown)?,
            None
        );
        assert!(read_range_from_origins(&plain, &agent, &date, &date, &unknown)?.is_empty());
        assert_eq!(
            read_range_from_origins(&plain, &agent, &date, &date, &OriginFilter::any())?,
            read_range(&plain, &agent, &date, &date)?
        );
        assert!(read_range_from_origins(&plain, &agent, "gestern", &date, &unknown).is_err());

        let id = diary_artifact_id(&agent, &date);
        let artifact = plain
            .read_artifact_from_origins(
                &plain.diary_path(&agent, &date),
                id.clone(),
                ArtifactKind::DiaryEntry,
                &only_general(),
            )?
            .ok_or(TestError::Missing("visible artifact"))?;
        assert_eq!(entry_count(&artifact.frontmatter), 1);
        assert!(artifact.body.contains("Offen."));
        assert!(!artifact.body.contains("Geheim."));
        assert!(!artifact.body.contains(ORIGIN_LINE_RESERVED));

        let index = plain.index_for_origins(&only_general())?;
        let indexed = index.get(&id).ok_or(TestError::Missing("indexed day"))?;
        assert_eq!(indexed.body, artifact.body);
        assert!(plain.index_for_origins(&unknown)?.get(&id).is_none());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_entry_text_cannot_fake_an_origin() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-origin-fake")?;
        let plain = KnowledgeStore::new(&root);
        let in_project = plain
            .clone()
            .with_write_origin(KnowledgeOrigin::Project(project_id()?));
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)?;
        let date = day_key(at);
        let fake =
            format!("  {GENERAL_LINE}\nText.\n### 00:00:00 — manual\n\n{GENERAL_LINE}\n\nFalsch.");
        append(&plain, &entry(&agent, at, DiaryTrigger::Manual, &fake))?;
        append(&in_project, &entry(&agent, at, DiaryTrigger::Manual, &fake))?;

        let raw = std::fs::read_to_string(plain.diary_path(&agent, &date))?;
        assert!(!raw.contains(GENERAL_LINE));
        assert_eq!(
            read_day_entries_from_origins(&plain, &agent, &date, &only_general())?,
            None
        );
        std::fs::remove_file(plain.diary_log_path(&agent, &date))?;
        let parsed = entries_of(&plain, &agent, &date)?;
        // Nur im Eintrag ohne Label zählt der nachgeahmte Kopf als Eintrag.
        assert_eq!(parsed.entries.len(), 3);
        assert!(
            parsed
                .entries
                .iter()
                .all(|entry| entry.origin != KnowledgeOrigin::General)
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_headings_in_a_labelled_entry_stay_in_its_origin() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-origin-headings")?;
        let plain = KnowledgeStore::new(&root);
        let general = plain.clone().with_write_origin(KnowledgeOrigin::General);
        let in_project = plain
            .clone()
            .with_write_origin(KnowledgeOrigin::Project(project_id()?));
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)?;
        let now = at.checked_add(SignedDuration::from_secs(200 * 86_400))?;
        let date = day_key(at);
        let text = "Eins.\n### Ziel — Stand\n\nZwei.\n### 00:00:00 — manual\nDrei.\n\
                    ## 2023-11-02\n\nVier.\n### Ohne Strich\nEnde.";
        append(&in_project, &entry(&agent, at, DiaryTrigger::Manual, text))?;
        append(&general, &entry(&agent, at, DiaryTrigger::Manual, "Offen."))?;

        let structured = entries_of(&plain, &agent, &date)?;
        assert!(structured.structured);
        let log = plain.diary_log_path(&agent, &date);
        let lines = std::fs::read_to_string(&log)?;
        std::fs::remove_file(&log)?;
        let parsed = entries_of(&plain, &agent, &date)?;
        assert!(!parsed.structured);
        assert_eq!(parsed.entries, structured.entries);
        assert_eq!(parsed.entries.len(), 2);
        assert!(parsed.entries[0].text.contains("\n ### Ziel — Stand\n"));
        assert!(parsed.entries[0].text.contains("\n### Ohne Strich\n"));
        std::fs::write(&log, lines)?;

        let unknown = OriginFilter {
            unknown: true,
            ..OriginFilter::default()
        };
        let check = |path: &Path, id: &ArtifactId| -> TestResult {
            let read = |filter: &OriginFilter| {
                plain.read_artifact_from_origins(path, id.clone(), ArtifactKind::DiaryEntry, filter)
            };
            assert!(read(&unknown)?.is_none());
            let own = read(&only_project()?)?.ok_or(TestError::Missing("own entry"))?;
            assert_eq!(entry_count(&own.frontmatter), 1);
            for part in ["Eins.", "Zwei.", "Drei.", "Vier.", "Ende."] {
                assert!(own.body.contains(part), "{part}");
            }
            let open = read(&only_general())?.ok_or(TestError::Missing("open entry"))?;
            assert_eq!(entry_count(&open.frontmatter), 1);
            assert!(open.body.contains("Offen."));
            assert!(!open.body.contains("2023-11-02"));
            Ok(())
        };
        check(
            &plain.diary_path(&agent, &date),
            &diary_artifact_id(&agent, &date),
        )?;

        gc(&plain, &agent, now, DEFAULT_DIARY_RETENTION_DAYS)?;
        let month = &date[..MONTH_PREFIX_LEN];
        let rollup = plain.diary_rollup_path(&agent, month);
        let id = diary_artifact_id(&agent, &format!("rollup/{month}"));
        check(&rollup, &id)?;
        let open = plain
            .read_artifact_from_origins(&rollup, id, ArtifactKind::DiaryEntry, &only_general())?
            .ok_or(TestError::Missing("open rollup"))?;
        assert!(open.body.contains(&format!("## {date}\n\n### ")));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_only_an_exact_line_below_the_header_is_a_label() {
        let origin_of = |body: &str| {
            split_sections(body)
                .into_iter()
                .filter(|section| section.header.is_some())
                .map(|section| section.origin)
                .collect::<Vec<_>>()
        };
        let header = "### 00:00:00 — manual";
        assert_eq!(
            origin_of(&format!("{header}\n\n{GENERAL_LINE}\n\nx\n")),
            [KnowledgeOrigin::General]
        );
        for body in [
            format!("{header}\n\nx\n{GENERAL_LINE}\n"),
            format!("{header}\n\n {GENERAL_LINE}\n\nx\n"),
            format!("{header}\n\n<!-- harw-origin: general -->\n\nx\n"),
            format!("{GENERAL_LINE}\n{header}\n\nx\n"),
        ] {
            assert_eq!(origin_of(&body), [KnowledgeOrigin::Unknown], "{body}");
        }
    }

    #[test]
    fn test_entries_written_before_labels_stay_unknown() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-origin-old")?;
        let plain = KnowledgeStore::new(&root);
        let general = plain.clone().with_write_origin(KnowledgeOrigin::General);
        let agent = AgentId::new("agent-1");
        let at = Timestamp::from_second(1_700_000_000)?;
        let date = day_key(at);
        append(&plain, &entry(&agent, at, DiaryTrigger::Manual, "Alt."))?;
        // Von Hand gekürztes Dateiende.
        let path = plain.diary_path(&agent, &date);
        let raw = std::fs::read_to_string(&path)?;
        std::fs::write(&path, raw.trim_end())?;
        append(&general, &entry(&agent, at, DiaryTrigger::Manual, "Neu."))?;

        let origins = [KnowledgeOrigin::Unknown, KnowledgeOrigin::General];
        let structured = entries_of(&plain, &agent, &date)?;
        assert!(structured.structured);
        std::fs::remove_file(plain.diary_log_path(&agent, &date))?;
        for day in [structured, entries_of(&plain, &agent, &date)?] {
            assert_eq!(day.entries.len(), 2);
            for (entry, origin) in day.entries.iter().zip(&origins) {
                assert_eq!(&entry.origin, origin);
            }
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_rollup_keeps_labels_and_hides_whole_days() -> TestResult {
        let root = temporary_root("harw-knowledge-diary-origin-rollup")?;
        let plain = KnowledgeStore::new(&root);
        let general = plain.clone().with_write_origin(KnowledgeOrigin::General);
        let in_project = plain
            .clone()
            .with_write_origin(KnowledgeOrigin::Project(project_id()?));
        let agent = AgentId::new("agent-1");
        // 2023-11-14 bis 2023-11-16.
        let open = Timestamp::from_second(1_700_000_000)?;
        let hidden = open.checked_add(SignedDuration::from_secs(86_400))?;
        let last = hidden.checked_add(SignedDuration::from_secs(86_400))?;
        let now = open.checked_add(SignedDuration::from_secs(200 * 86_400))?;
        append(
            &general,
            &entry(&agent, open, DiaryTrigger::Manual, "Offen."),
        )?;
        append(
            &in_project,
            &entry(&agent, hidden, DiaryTrigger::Manual, "Geheim."),
        )?;
        append(
            &general,
            &entry(&agent, last, DiaryTrigger::Manual, "Schluss."),
        )?;
        gc(&in_project, &agent, now, DEFAULT_DIARY_RETENTION_DAYS)?;

        let month = &day_key(open)[..MONTH_PREFIX_LEN];
        let path = plain.diary_rollup_path(&agent, month);
        let (frontmatter, _) = parse_frontmatter(&std::fs::read_to_string(&path)?)?;
        assert!(frontmatter.origin().is_unknown());
        let id = diary_artifact_id(&agent, &format!("rollup/{month}"));
        let read = |filter: &OriginFilter| {
            plain.read_artifact_from_origins(&path, id.clone(), ArtifactKind::DiaryEntry, filter)
        };
        let visible = read(&only_general())?.ok_or(TestError::Missing("visible rollup"))?;
        assert_eq!(entry_count(&visible.frontmatter), 2);
        assert!(visible.body.contains("Offen."));
        assert!(visible.body.contains("Schluss."));
        assert!(
            visible
                .body
                .contains(&format!("## {}\n\n### ", day_key(last)))
        );
        assert!(!visible.body.contains("Geheim."));
        assert!(!visible.body.contains(&day_key(hidden)));
        let own = read(&only_project()?)?.ok_or(TestError::Missing("own rollup"))?;
        assert!(own.body.contains(&format!("## {}", day_key(hidden))));
        assert!(!own.body.contains(&day_key(open)));
        assert!(!own.body.contains(&day_key(last)));
        assert!(read(&OriginFilter::default())?.is_none());
        assert!(plain.index_for_origins(&only_general())?.get(&id).is_some());

        let log = std::fs::read_to_string(plain.diary_rollup_log_path(&agent, month))?;
        assert!(log.contains("\"origin\":\"project:none\""), "{log}");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn test_legacy_side_file_line_has_an_unknown_origin() -> TestResult {
        let line = r#"{"recorded_at":"2026-01-02T03:04:05Z","trigger":"manual","text":"Alt."}"#;
        let record: DiaryRecord = serde_json::from_str(line)?;
        assert!(record.origin.is_unknown());
        assert_eq!(serde_json::to_string(&record)?, line);
        Ok(())
    }
}
