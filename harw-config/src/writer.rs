//! `ConfigWriter` — editiert genau eine `config.toml` mit `toml_edit` und
//! erhält dabei Kommentare/Formatierung (Contract
//! `docs/design/config-scopes.md` §5).
//!
//! # Verantwortung
//! Dieses Modul kennt nur das `[permissions]`-Schema
//! ([`PermissionsSection`], [`RuleToml`]) sowie die generische
//! `set_value`/`get_value`-Punktnotation für beliebige Schlüssel. Es besitzt
//! die Backup-Rotation und den atomaren Schreibpfad; das Muster stammt aus
//! `harw-install/src/migration.rs:61-267` (Parse → Backup → Ändern →
//! Schreiben).
//!
//! # Fehlersemantik
//! [`ConfigWriter::save`] validiert das Dokument **vor** dem Schreiben
//! (fail closed): schlägt die Re-Deserialisierung in [`PermissionsSection`]
//! oder deren [`PermissionsSection::validate`] fehl, bleibt die Datei auf
//! der Platte unverändert.
//!
//! # Nebenläufigkeit
//! Ein [`ConfigWriter`] hält das Dokument exklusiv im Prozessspeicher, bis
//! `save()` läuft. Parallele Schreiber auf denselben Pfad sind
//! durch eine kooperierende Sidecar-Dateisperre geschützt. Normale Writer
//! verweigern veraltete Snapshots; `open_locked` hält die Sperre bis Drop.

use std::fs;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::Deserialize;
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, Value, value};

use crate::error::{ConfigError, ConfigResult};
use crate::permissions_toml::{PermissionsSection, RuleToml};

/// Committed write, optionally carrying a post-rename durability warning.
pub use harw_fsutil::AtomicWriteOutcome as ConfigSaveOutcome;

/// Höchste Anzahl aufbewahrter Backups (`<datei>.bak.<n>`); ältere werden
/// nach jedem `save()` gelöscht.
const MAX_BACKUPS: usize = 5;

/// Wählt, in welche Regelliste (`[[permissions.allow]]` oder
/// `[[permissions.deny]]`) `append_rule`/`remove_rule` schreiben.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleKind {
    /// `[[permissions.allow]]`.
    Allow,
    /// `[[permissions.deny]]`.
    Deny,
}

impl RuleKind {
    /// TOML-Schlüssel innerhalb von `[permissions]` (`"allow"`/`"deny"`).
    fn table_key(self) -> &'static str {
        match self {
            RuleKind::Allow => "allow",
            RuleKind::Deny => "deny",
        }
    }
}

/// Editiert eine einzelne TOML-Datei unter `[permissions]`.
///
/// # Description
/// Hält den Zielpfad und das geparste [`DocumentMut`] im Speicher. Alle
/// `set_*`/`append_*`/`remove_*`-Methoden mutieren nur das In-Memory-Dokument;
/// erst [`ConfigWriter::save`] validiert und persistiert.
#[derive(Debug)]
pub struct ConfigWriter {
    path: PathBuf,
    doc: DocumentMut,
    original: Mutex<Option<String>>,
    // The stable sidecar inode survives atomic replacement of the TOML file.
    lock: Option<fs::File>,
}

impl ConfigWriter {
    /// Öffnet `path` zur Bearbeitung.
    ///
    /// # Description
    /// Fehlt die Datei, entsteht ein leeres Dokument. Das Elternverzeichnis
    /// wird bei Bedarf angelegt und auf `0700` gesetzt (analog
    /// `harw-home/src/trust.rs`).
    ///
    /// # Errors
    /// - [`ConfigError::TomlParse`]: vorhandener Inhalt ist kein gültiges TOML.
    /// - [`ConfigError::ReadFailed`]: Lesefehler außer „nicht gefunden“.
    /// - [`ConfigError::Io`]: das Elternverzeichnis konnte nicht angelegt
    ///   oder nicht auf `0700` gesetzt werden.
    pub fn open(path: &Path) -> ConfigResult<Self> {
        Self::open_inner(path, false)
    }

    /// Open a fresh document and retain the cooperating lock until drop.
    ///
    /// Returns a busy error immediately if another writer holds the lock.
    /// Use this for transactions that publish live state after saving.
    pub fn open_locked(path: &Path) -> ConfigResult<Self> {
        Self::open_inner(path, true)
    }

    fn open_inner(path: &Path, retain_lock: bool) -> ConfigResult<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            ensure_private_dir(parent)?;
        }
        let lock = acquire_lock(path)?;
        let original = read_document(path)?;
        let doc = original
            .as_deref()
            .unwrap_or_default()
            .parse::<DocumentMut>()
            .map_err(|err| {
                ConfigError::toml_parse(
                    path,
                    original.as_deref().unwrap_or_default(),
                    err.span(),
                    err.message(),
                )
            })?;
        Ok(Self {
            path: path.to_path_buf(),
            doc,
            original: Mutex::new(original),
            lock: retain_lock.then_some(lock),
        })
    }

    /// Candidate document for typed validation and resolution before save.
    #[must_use]
    pub fn document(&self) -> String {
        self.doc.to_string()
    }

    /// Mutable access to the in-memory document for typed editors inside
    /// this crate (`crate::dod_home`) that need inline-table-aware edits,
    /// which [`Self::set_value`] does not offer (it replaces a non-table
    /// value, including an inline table, with an empty table). Changes stay
    /// in memory until [`Self::save`]; callers validate their own section
    /// before saving.
    pub(crate) fn document_mut(&mut self) -> &mut DocumentMut {
        &mut self.doc
    }

    /// Setzt `[permissions] default_mode`.
    ///
    /// # Arguments
    /// - `mode` (`&str`): sollte `ask`, `auto` oder `full` sein;
    ///   `PermissionsSection::validate` prüft dies erst bei `save()`.
    ///
    /// # Errors
    /// - [`ConfigError::WriterShapeMismatch`]: interner Invariantenbruch
    ///   beim Normalisieren von `[permissions]` zu einer Tabelle (siehe
    ///   [`ensure_table`]; sollte bei ausschließlicher Nutzung dieser API
    ///   nie auftreten).
    pub fn set_default_mode(&mut self, mode: &str) -> ConfigResult<()> {
        self.permissions_table()?
            .insert("default_mode", value(mode));
        Ok(())
    }

    /// Setzt `[permissions] approval_timeout_secs`.
    ///
    /// # Errors
    /// - [`ConfigError::WriterShapeMismatch`][]: siehe
    ///   [`ConfigWriter::set_default_mode`].
    pub fn set_approval_timeout(&mut self, secs: u64) -> ConfigResult<()> {
        let as_i64 = i64::try_from(secs).unwrap_or(i64::MAX);
        self.permissions_table()?
            .insert("approval_timeout_secs", value(as_i64));
        Ok(())
    }

    /// Hängt `rule` an `[[permissions.allow]]` bzw. `[[permissions.deny]]` an.
    ///
    /// # Returns
    /// `true`, wenn die Regel neu angehängt wurde; `false`, wenn eine
    /// identische Regel (`tool` **und** `pattern`) bereits vorhanden war
    /// (kein Duplikat, keine Änderung).
    ///
    /// # Errors
    /// - [`ConfigError::WriterShapeMismatch`][]: siehe
    ///   [`ConfigWriter::set_default_mode`].
    pub fn append_rule(&mut self, kind: RuleKind, rule: &RuleToml) -> ConfigResult<bool> {
        let array = self.rule_array(kind)?;
        if rule_array_contains(array, rule) {
            return Ok(false);
        }
        array.push(rule_to_table(rule));
        Ok(true)
    }

    /// Entfernt die Regel an `index` aus `[[permissions.allow]]` bzw.
    /// `[[permissions.deny]]`.
    ///
    /// # Returns
    /// Die entfernte Regel, oder `None`, wenn `index` außerhalb der aktuellen
    /// Länge liegt (keine Änderung).
    ///
    /// # Errors
    /// - [`ConfigError::WriterShapeMismatch`][]: siehe
    ///   [`ConfigWriter::set_default_mode`].
    pub fn remove_rule(&mut self, kind: RuleKind, index: usize) -> ConfigResult<Option<RuleToml>> {
        let array = self.rule_array(kind)?;
        if index >= array.len() {
            return Ok(None);
        }
        Ok(Some(table_to_rule(&array.remove(index))))
    }

    /// Hängt `root` an `[permissions] extra_roots` an.
    ///
    /// # Returns
    /// `true`, wenn der Pfad neu angehängt wurde; `false`, wenn er bereits
    /// enthalten war.
    ///
    /// # Errors
    /// - [`ConfigError::WriterShapeMismatch`][]: siehe
    ///   [`ConfigWriter::set_default_mode`].
    pub fn append_extra_root(&mut self, root: &Path) -> ConfigResult<bool> {
        let root_str = root.to_string_lossy().into_owned();
        let array = self.extra_roots_array()?;
        if array_contains_str(array, &root_str) {
            return Ok(false);
        }
        array.push(root_str);
        Ok(true)
    }

    /// Entfernt `root` aus `[permissions] extra_roots`.
    ///
    /// # Returns
    /// `true`, wenn der Pfad entfernt wurde; `false`, wenn er nicht
    /// enthalten war.
    ///
    /// # Errors
    /// - [`ConfigError::WriterShapeMismatch`][]: siehe
    ///   [`ConfigWriter::set_default_mode`].
    pub fn remove_extra_root(&mut self, root: &Path) -> ConfigResult<bool> {
        let root_str = root.to_string_lossy().into_owned();
        let array = self.extra_roots_array()?;
        Ok(match array_index_of_str(array, &root_str) {
            Some(index) => {
                array.remove(index);
                true
            }
            None => false,
        })
    }

    /// Setzt einen beliebigen Wert über einen punktgetrennten Schlüsselpfad
    /// (z. B. `"permissions.default_mode"`). Zwischentabellen entstehen bei
    /// Bedarf; ein Nicht-Tabellen-Wert auf dem Pfad wird durch eine leere
    /// Tabelle ersetzt.
    ///
    /// # Errors
    /// - [`ConfigError::WriterShapeMismatch`][]: siehe
    ///   [`ConfigWriter::set_default_mode`].
    pub fn set_value(&mut self, dotted_key: &str, item: Item) -> ConfigResult<()> {
        let segments: Vec<&str> = dotted_key.split('.').collect();
        set_value_in_table(self.doc.as_table_mut(), &segments, item)
    }

    /// Entfernt einen per Punktnotation adressierten Wert, falls er existiert.
    ///
    /// Leere Zwischentabellen bleiben bewusst erhalten: das erhält Kommentare
    /// und die bestehende Dokumentstruktur besser als ein rekursives Aufräumen.
    pub fn remove_value(&mut self, dotted_key: &str) -> bool {
        let segments: Vec<&str> = dotted_key.split('.').collect();
        remove_value_in_table(self.doc.as_table_mut(), &segments)
    }

    /// Liest einen Wert über einen punktgetrennten Schlüsselpfad als
    /// menschenlesbaren String.
    ///
    /// # Returns
    /// `Some(text)` für einen skalaren Wert (String unquotiert, sonst die
    /// TOML-Textform); `None`, wenn der Pfad fehlt oder auf eine Tabelle/ein
    /// Array zeigt.
    #[must_use]
    pub fn get_value(&self, dotted_key: &str) -> Option<String> {
        let mut item: &Item = self.doc.as_item();
        for segment in dotted_key.split('.') {
            item = item.as_table().and_then(|table| table.get(segment))?;
        }
        match item {
            Item::Value(value) => Some(value_to_display_string(value)),
            _ => None,
        }
    }

    /// Validiert das Dokument gegen [`PermissionsSection`] und schreibt es
    /// danach atomar zurück; ein Backup wird vorher rotiert.
    ///
    /// # Errors
    /// - [`ConfigError::TomlParse`]: das gerenderte Dokument ist nicht mehr
    ///   valides TOML (sollte bei ausschließlicher Nutzung dieser API nicht
    ///   auftreten, da `toml_edit` stets syntaktisch gültiges TOML erzeugt).
    /// - [`ConfigError::Invalid`]: die resultierende `[permissions]`-Sektion
    ///   verletzt [`PermissionsSection::validate`] — die Datei bleibt
    ///   unverändert (fail closed).
    /// - [`ConfigError::Io`]: Backup oder Schreiben vor dem Commit schlugen fehl.
    /// - [`ConfigError::CommittedDurabilityUncertain`]: bereits geschrieben,
    ///   aber Verzeichnis-Synchronisierung fehlgeschlagen.
    pub fn save(&self) -> ConfigResult<()> {
        match self.save_with_outcome()? {
            ConfigSaveOutcome::Committed => Ok(()),
            ConfigSaveOutcome::DurabilityUncertain(error) => {
                Err(ConfigError::CommittedDurabilityUncertain(error))
            }
        }
    }

    /// Save and distinguish pre-commit errors from committed durability warnings.
    ///
    /// Both successful outcomes advance the writer snapshot. Callers publishing
    /// live state must publish both outcomes and surface any durability warning.
    pub fn save_with_outcome(&self) -> ConfigResult<ConfigSaveOutcome> {
        self.save_with_write(harw_fsutil::write_atomic_with_outcome)
    }

    fn save_with_write(
        &self,
        write: impl FnOnce(
            &Path,
            &[u8],
            harw_fsutil::AtomicWriteOptions,
        ) -> io::Result<ConfigSaveOutcome>,
    ) -> ConfigResult<ConfigSaveOutcome> {
        let _lock = if self.lock.is_none() {
            Some(acquire_lock(&self.path)?)
        } else {
            None
        };
        let mut original = self.original.lock().unwrap_or_else(PoisonError::into_inner);
        if read_document(&self.path)? != *original {
            return Err(ConfigError::Invalid(
                "configuration conflict: reopen the file before saving".to_owned(),
            ));
        }
        let rendered = self.doc.to_string();

        let parsed: PermissionsOnlyDocument = toml::from_str(&rendered).map_err(|err| {
            ConfigError::toml_parse(&self.path, &rendered, err.span(), err.message())
        })?;
        parsed
            .permissions
            .validate()
            .map_err(ConfigError::Invalid)?;

        rotate_backups(&self.path)?;
        let outcome = write(
            &self.path,
            rendered.as_bytes(),
            harw_fsutil::AtomicWriteOptions::with_mode(0o600),
        )?;
        *original = Some(rendered);
        Ok(outcome)
    }

    /// Liefert `[permissions]` als veränderliche Tabelle, legt sie bei
    /// Bedarf an.
    ///
    /// # Errors
    /// - [`ConfigError::WriterShapeMismatch`]: siehe [`ensure_table`].
    fn permissions_table(&mut self) -> ConfigResult<&mut Table> {
        ensure_table(self.doc.as_table_mut(), "permissions")
    }

    /// Liefert `[[permissions.allow]]`/`[[permissions.deny]]` als
    /// veränderliches Array-of-Tables, legt es bei Bedarf an.
    ///
    /// # Errors
    /// - [`ConfigError::WriterShapeMismatch`]: siehe [`ensure_table`] bzw.
    ///   [`ensure_array_of_tables`].
    fn rule_array(&mut self, kind: RuleKind) -> ConfigResult<&mut ArrayOfTables> {
        let permissions = ensure_table(self.doc.as_table_mut(), "permissions")?;
        ensure_array_of_tables(permissions, kind.table_key())
    }

    /// Liefert `[permissions] extra_roots` als veränderliches Array, legt es
    /// bei Bedarf an.
    ///
    /// # Errors
    /// - [`ConfigError::WriterShapeMismatch`]: siehe [`ensure_table`] bzw.
    ///   [`ensure_array`].
    fn extra_roots_array(&mut self) -> ConfigResult<&mut Array> {
        let permissions = ensure_table(self.doc.as_table_mut(), "permissions")?;
        ensure_array(permissions, "extra_roots")
    }
}

// Never delete the sidecar: unlinking would allow separate lock inodes.
fn acquire_lock(path: &Path) -> ConfigResult<fs::File> {
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(Path::new(&lock_path))?;
    lock.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => ConfigError::Invalid(
            "configuration busy: another writer holds the lock; retry".to_owned(),
        ),
        fs::TryLockError::Error(error) => ConfigError::Io(error),
    })?;
    Ok(lock)
}

fn read_document(path: &Path) -> ConfigResult<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ConfigError::ReadFailed {
            path: path.display().to_string(),
            reason: error.to_string(),
        }),
    }
}

/// Nur zur Validierung vor `save()`: liest ausschließlich `[permissions]`
/// aus dem vollständigen gerenderten Dokument; alle anderen Top-Level-Keys
/// werden ignoriert (kein `deny_unknown_fields`).
#[derive(Debug, Deserialize)]
struct PermissionsOnlyDocument {
    #[serde(default)]
    permissions: PermissionsSection,
}

/// Stellt sicher, dass `table[key]` eine Tabelle ist (legt sie an oder
/// ersetzt einen Nicht-Tabellen-Wert), und gibt eine veränderliche Referenz
/// darauf zurück.
///
/// # Errors
/// - [`ConfigError::WriterShapeMismatch`]: `table[key]` wurde gerade erst
///   auf eine Tabelle normalisiert, ließ sich aber nicht als Tabelle
///   zurücklesen — ein interner Invariantenbruch, der bei ausschließlicher
///   Nutzung von `toml_edit::Table::insert`/`get_mut` hier nicht auftreten
///   sollte.
fn ensure_table<'a>(table: &'a mut Table, key: &str) -> ConfigResult<&'a mut Table> {
    if !matches!(table.get(key), Some(item) if item.is_table()) {
        table.insert(key, Item::Table(Table::new()));
    }
    table
        .get_mut(key)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| ConfigError::WriterShapeMismatch {
            key: key.to_owned(),
            expected: "table",
        })
}

/// Stellt sicher, dass `table[key]` ein Array-of-Tables ist, und gibt eine
/// veränderliche Referenz darauf zurück.
///
/// # Errors
/// - [`ConfigError::WriterShapeMismatch`]: siehe [`ensure_table`], hier für
///   `expected = "array of tables"`.
fn ensure_array_of_tables<'a>(
    table: &'a mut Table,
    key: &str,
) -> ConfigResult<&'a mut ArrayOfTables> {
    if !matches!(table.get(key), Some(item) if item.is_array_of_tables()) {
        table.insert(key, Item::ArrayOfTables(ArrayOfTables::new()));
    }
    table
        .get_mut(key)
        .and_then(Item::as_array_of_tables_mut)
        .ok_or_else(|| ConfigError::WriterShapeMismatch {
            key: key.to_owned(),
            expected: "array of tables",
        })
}

/// Stellt sicher, dass `table[key]` ein Inline-Array ist, und gibt eine
/// veränderliche Referenz darauf zurück.
///
/// # Errors
/// - [`ConfigError::WriterShapeMismatch`]: siehe [`ensure_table`], hier für
///   `expected = "array"`.
fn ensure_array<'a>(table: &'a mut Table, key: &str) -> ConfigResult<&'a mut Array> {
    if !matches!(table.get(key), Some(item) if item.is_array()) {
        table.insert(key, Item::Value(Value::Array(Array::new())));
    }
    table
        .get_mut(key)
        .and_then(Item::as_array_mut)
        .ok_or_else(|| ConfigError::WriterShapeMismatch {
            key: key.to_owned(),
            expected: "array",
        })
}

/// Setzt `item` rekursiv unter `segments` in `table` (letztes Segment =
/// Blattschlüssel); Zwischensegmente werden über [`ensure_table`] normalisiert.
///
/// # Errors
/// - [`ConfigError::WriterShapeMismatch`]: siehe [`ensure_table`].
fn set_value_in_table(table: &mut Table, segments: &[&str], item: Item) -> ConfigResult<()> {
    match segments {
        [] => Ok(()),
        [last] => {
            if let Some(existing) = table.get_mut(last) {
                let mut item = item;
                if let (Some(old), Some(new)) = (existing.as_value(), item.as_value_mut()) {
                    *new.decor_mut() = old.decor().clone();
                }
                // Updating the Item preserves the original key's comments and format.
                *existing = item;
            } else {
                table.insert(last, item);
            }
            Ok(())
        }
        [head, rest @ ..] => {
            let child = ensure_table(table, head)?;
            set_value_in_table(child, rest, item)
        }
    }
}

fn remove_value_in_table(table: &mut Table, segments: &[&str]) -> bool {
    match segments {
        [] => false,
        [key] => table.remove(key).is_some(),
        [key, rest @ ..] => table
            .get_mut(key)
            .and_then(Item::as_table_mut)
            .is_some_and(|child| remove_value_in_table(child, rest)),
    }
}

/// Baut eine `RuleToml` in eine `toml_edit::Table` (`tool`, optional
/// `pattern`) um.
fn rule_to_table(rule: &RuleToml) -> Table {
    let mut table = Table::new();
    table.insert("tool", value(rule.tool.as_str()));
    if let Some(pattern) = &rule.pattern {
        table.insert("pattern", value(pattern.as_str()));
    }
    table
}

/// Liest eine `RuleToml` aus einer `toml_edit::Table` zurück; ein fehlendes
/// `tool` wird als leerer String gelesen (Validierung erfolgt separat über
/// [`RuleToml::validate`]).
fn table_to_rule(table: &Table) -> RuleToml {
    RuleToml {
        tool: table
            .get("tool")
            .and_then(Item::as_str)
            .unwrap_or_default()
            .to_owned(),
        // Runde 5, Teil E: `match`/`path` sind Aliasse von `pattern`
        // (siehe `RuleToml::pattern`), damit Dubletten- und Entfernen-Suche
        // handgeschriebene Regeln ebenfalls erkennt.
        pattern: ["pattern", "match", "path"]
            .iter()
            .find_map(|key| table.get(key).and_then(Item::as_str))
            .map(str::to_owned),
    }
}

/// `true`, wenn `array` bereits eine Regel mit identischem `tool` **und**
/// `pattern` enthält.
fn rule_array_contains(array: &ArrayOfTables, rule: &RuleToml) -> bool {
    array.iter().any(|table| {
        let existing = table_to_rule(table);
        existing.tool == rule.tool && existing.pattern == rule.pattern
    })
}

/// `true`, wenn `array` den String `needle` als Element enthält.
fn array_contains_str(array: &Array, needle: &str) -> bool {
    array.iter().any(|v| v.as_str() == Some(needle))
}

/// Index von `needle` in `array`, falls vorhanden.
fn array_index_of_str(array: &Array, needle: &str) -> Option<usize> {
    array.iter().position(|v| v.as_str() == Some(needle))
}

/// Menschenlesbare Textform eines `toml_edit::Value` (Strings unquotiert,
/// alle anderen Typen über ihre TOML-Textform).
fn value_to_display_string(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        return s.to_owned();
    }
    value.to_string().trim().to_owned()
}

/// Legt `dir` an (rekursiv) und setzt Rechte `0700`, analog
/// `harw-home/src/trust.rs`.
///
/// # Errors
/// - [`ConfigError::Io`]: Anlegen oder Rechtesetzen schlug fehl.
fn ensure_private_dir(dir: &Path) -> ConfigResult<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Kopiert `path` (falls vorhanden) nach `<path>.bak.<n>` mit der
/// nächsthöheren, bisher unbenutzten Nummer, und löscht danach die
/// ältesten Backups, sofern mehr als [`MAX_BACKUPS`] existieren.
///
/// # Errors
/// - [`ConfigError::Io`]: Lesen der Quelldatei, Schreiben des Backups oder
///   Verzeichnis-Scan schlugen fehl.
fn rotate_backups(path: &Path) -> ConfigResult<()> {
    let content = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(ConfigError::from(source)),
    };

    let mut numbers = collect_backup_numbers(path)?;
    let next = numbers.iter().max().map_or(1, |max| max.saturating_add(1));
    fs::write(backup_candidate(path, next), &content)?;
    numbers.push(next);

    numbers.sort_unstable();
    while numbers.len() > MAX_BACKUPS {
        let oldest = numbers.remove(0);
        // Best effort: ein bereits fehlendes altes Backup ist kein Fehler.
        let _ = fs::remove_file(backup_candidate(path, oldest));
    }
    Ok(())
}

/// Baut den Backup-Pfad `<path>.bak.<n>` für eine gegebene Nummer.
fn backup_candidate(path: &Path, n: u32) -> PathBuf {
    let mut name = path.file_name().map(|f| f.to_owned()).unwrap_or_default();
    name.push(format!(".bak.{n}"));
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

/// Sammelt die Nummern aller vorhandenen `<dateiname>.bak.<n>`-Einträge im
/// Elternverzeichnis von `path`.
fn collect_backup_numbers(path: &Path) -> ConfigResult<Vec<u32>> {
    let Some(file_name) = path.file_name().and_then(|f| f.to_str()) else {
        return Ok(Vec::new());
    };
    let dir: PathBuf = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let prefix = format!("{file_name}.bak.");

    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(ConfigError::from(source)),
    };

    let mut numbers = Vec::new();
    for entry in entries {
        let entry = entry.map_err(ConfigError::from)?;
        if let Some(name) = entry.file_name().to_str()
            && let Some(suffix) = name.strip_prefix(&prefix)
            && let Ok(n) = suffix.parse::<u32>()
        {
            numbers.push(n);
        }
    }
    Ok(numbers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn temp_config_path(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        dir.path().join(name)
    }

    #[test]
    fn post_commit_sync_warning_advances_writer_snapshot() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("config.toml");
        let mut writer = ConfigWriter::open_locked(&path).map_err(ctx("locked writer"))?;
        writer
            .set_value("tui.language", value("de"))
            .map_err(ctx("set German"))?;
        let outcome = writer
            .save_with_write(|path, bytes, options| {
                harw_fsutil::write_atomic_with_outcome(path, bytes, options)?;
                Ok(ConfigSaveOutcome::DurabilityUncertain(io::Error::other(
                    "injected directory fsync error",
                )))
            })
            .map_err(ctx("save with post-commit warning"))?;
        assert!(matches!(outcome, ConfigSaveOutcome::DurabilityUncertain(_)));
        assert_eq!(
            read_document(&path).map_err(ctx("read committed"))?,
            Some(writer.document())
        );
        writer
            .set_value("tui.language", value("ja"))
            .map_err(ctx("set Japanese"))?;
        // This would conflict if the writer retained its pre-commit snapshot.
        writer.save().map_err(ctx("save after uncertain commit"))?;
        assert_eq!(
            read_document(&path).map_err(ctx("read final"))?,
            Some(writer.document())
        );
        Ok(())
    }

    #[test]
    fn test_open_missing_file_creates_private_parent_dir() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let nested = dir.path().join("nested").join("config.toml");

        let writer = ConfigWriter::open(&nested).map_err(ctx("open missing file"))?;
        assert!(!nested.exists());
        let parent = nested.parent().ok_or(TestError::Missing("parent"))?;
        let parent_mode = fs::metadata(parent)
            .map_err(ctx("parent metadata"))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent_mode, 0o700);
        assert!(writer.get_value("permissions.default_mode").is_none());
        Ok(())
    }

    #[test]
    fn test_set_default_mode_and_save_round_trips() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");

        let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;
        writer
            .set_default_mode("auto")
            .map_err(ctx("set_default_mode"))?;
        writer.save().map_err(ctx("save"))?;

        let reopened = ConfigWriter::open(&path).map_err(ctx("reopen"))?;
        assert_eq!(
            reopened.get_value("permissions.default_mode"),
            Some("auto".to_owned())
        );
        Ok(())
    }

    #[test]
    fn test_save_preserves_existing_comment() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");
        fs::write(
            &path,
            "# wichtiger Kommentar\ndefault_provider = \"anthropic\"\n",
        )
        .map_err(ctx("seed file"))?;

        let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;
        writer
            .set_default_mode("ask")
            .map_err(ctx("set_default_mode"))?;
        writer.save().map_err(ctx("save"))?;

        let content = fs::read_to_string(&path).map_err(ctx("read back"))?;
        assert!(content.contains("# wichtiger Kommentar"));
        assert!(content.contains("default_provider = \"anthropic\""));
        assert!(content.contains("default_mode = \"ask\""));
        Ok(())
    }

    #[test]
    fn test_save_creates_first_backup_as_bak_1() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");
        fs::write(&path, "default_provider = \"anthropic\"\n").map_err(ctx("seed file"))?;

        let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;
        writer
            .set_default_mode("ask")
            .map_err(ctx("set_default_mode"))?;
        writer.save().map_err(ctx("save"))?;

        assert!(backup_candidate(&path, 1).exists());
        Ok(())
    }

    #[test]
    fn test_save_keeps_only_five_newest_backups() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");
        fs::write(&path, "default_provider = \"anthropic\"\n").map_err(ctx("seed file"))?;

        for i in 0..7 {
            let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;
            writer
                .set_approval_timeout(10 + i)
                .map_err(ctx("set_approval_timeout"))?;
            writer.save().map_err(ctx("save"))?;
        }

        for n in 1..=2 {
            assert!(
                !backup_candidate(&path, n).exists(),
                "bak.{n} should be pruned"
            );
        }
        for n in 3..=7 {
            assert!(backup_candidate(&path, n).exists(), "bak.{n} should remain");
        }
        Ok(())
    }

    #[test]
    fn test_append_rule_dedupes_identical_rules() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");
        let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;

        let rule = RuleToml {
            tool: "shell.exec".to_owned(),
            pattern: Some("cargo check".to_owned()),
        };
        assert!(
            writer
                .append_rule(RuleKind::Allow, &rule)
                .map_err(ctx("append_rule"))?
        );
        assert!(
            !writer
                .append_rule(RuleKind::Allow, &rule)
                .map_err(ctx("append_rule dedupe"))?
        );
        writer.save().map_err(ctx("save"))?;

        let content = fs::read_to_string(&path).map_err(ctx("read back"))?;
        assert_eq!(content.matches("cargo check").count(), 1);
        Ok(())
    }

    #[test]
    fn test_remove_rule_returns_removed_value_and_shifts_indices() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");
        let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;

        writer
            .append_rule(
                RuleKind::Deny,
                &RuleToml {
                    tool: "fs.write".to_owned(),
                    pattern: None,
                },
            )
            .map_err(ctx("append_rule fs.write"))?;
        writer
            .append_rule(
                RuleKind::Deny,
                &RuleToml {
                    tool: "fs.delete".to_owned(),
                    pattern: None,
                },
            )
            .map_err(ctx("append_rule fs.delete"))?;

        let removed = writer
            .remove_rule(RuleKind::Deny, 0)
            .map_err(ctx("remove_rule 0"))?
            .ok_or(TestError::Missing("removed rule"))?;
        assert_eq!(removed.tool, "fs.write");
        assert!(
            writer
                .remove_rule(RuleKind::Deny, 5)
                .map_err(ctx("remove_rule 5"))?
                .is_none()
        );

        writer.save().map_err(ctx("save"))?;
        let content = fs::read_to_string(&path).map_err(ctx("read back"))?;
        assert!(!content.contains("fs.write"));
        assert!(content.contains("fs.delete"));
        Ok(())
    }

    #[test]
    fn test_append_and_remove_extra_root() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");
        let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;

        let root = Path::new("/home/user/scratch");
        assert!(
            writer
                .append_extra_root(root)
                .map_err(ctx("append_extra_root"))?
        );
        assert!(
            !writer
                .append_extra_root(root)
                .map_err(ctx("append_extra_root dedupe"))?
        );
        writer.save().map_err(ctx("save"))?;

        let reopened_content = fs::read_to_string(&path).map_err(ctx("read back"))?;
        assert!(reopened_content.contains("/home/user/scratch"));

        let mut writer = ConfigWriter::open(&path).map_err(ctx("reopen"))?;
        assert!(
            writer
                .remove_extra_root(root)
                .map_err(ctx("remove_extra_root"))?
        );
        assert!(
            !writer
                .remove_extra_root(root)
                .map_err(ctx("remove_extra_root again"))?
        );
        writer.save().map_err(ctx("save after removal"))?;

        let final_content = fs::read_to_string(&path).map_err(ctx("read back again"))?;
        assert!(!final_content.contains("/home/user/scratch"));
        Ok(())
    }

    #[test]
    fn test_invalid_mode_leaves_file_unchanged() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");
        fs::write(&path, "default_provider = \"anthropic\"\n").map_err(ctx("seed file"))?;
        let before = fs::read_to_string(&path).map_err(ctx("read before"))?;

        let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;
        writer
            .set_default_mode("yolo")
            .map_err(ctx("set_default_mode"))?;
        let result = writer.save();
        assert!(result.is_err());

        let after = fs::read_to_string(&path).map_err(ctx("read after failed save"))?;
        assert_eq!(before, after);
        assert!(!backup_candidate(&path, 1).exists());
        Ok(())
    }

    #[test]
    fn test_set_value_and_get_value_dotted_path() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");
        let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;

        writer
            .set_value("workspace.extra_roots_hint", value("/tmp/example"))
            .map_err(ctx("set_value"))?;
        assert_eq!(
            writer.get_value("workspace.extra_roots_hint"),
            Some("/tmp/example".to_owned())
        );
        assert!(writer.get_value("workspace.missing").is_none());
        assert!(writer.get_value("missing.entirely").is_none());
        Ok(())
    }

    #[test]
    fn test_remove_value_removes_only_the_requested_dotted_key() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");
        let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;
        writer
            .set_value("harness.uia_provider", value("fireworks"))
            .map_err(ctx("set_value uia_provider"))?;
        writer
            .set_value("harness.uia_model", value("old-model"))
            .map_err(ctx("set_value uia_model"))?;

        assert!(writer.remove_value("harness.uia_model"));
        assert!(!writer.remove_value("harness.uia_model"));
        assert_eq!(
            writer.get_value("harness.uia_provider"),
            Some("fireworks".to_owned())
        );
        assert!(writer.get_value("harness.uia_model").is_none());
        Ok(())
    }

    #[test]
    fn test_set_value_replaces_non_table_intermediate() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = temp_config_path(&dir, "config.toml");
        fs::write(&path, "permissions = \"not-a-table\"\n").map_err(ctx("seed file"))?;

        let mut writer = ConfigWriter::open(&path).map_err(ctx("open"))?;
        writer
            .set_default_mode("ask")
            .map_err(ctx("set_default_mode"))?;
        assert_eq!(
            writer.get_value("permissions.default_mode"),
            Some("ask".to_owned())
        );
        Ok(())
    }
}
