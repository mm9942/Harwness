//! Anhängender JSONL-Telemetrie-Sink mit Größenrotation und
//! Blake3-Prüfsumme.
//!
//! # Verantwortungsbereich
//! Trägt [`FileSink`], den ersten echten Implementierer von
//! [`harw_observe::TelemetrySink`] (Vertrag A.6,
//! `docs/design/build-history.md`). Schreibt jeden `record()`-Aufruf als
//! eine JSON-Zeile in eine anhängende Datei unter dem übergebenen
//! Verzeichnis; sobald die aktive Datei `max_bytes` erreicht oder
//! überschreitet, wird sie geschlossen, umbenannt und bekommt eine
//! `.blake3`-Beidatei mit ihrem Digest; danach nimmt eine neue leere
//! aktive Datei die nächsten Zeilen auf.
//!
//! # Grenzen
//! Aktive Datei, rotierte Dateien und Beidateien bleiben zusammen unter
//! einer Gesamtgrenze ([`DEFAULT_MAX_TOTAL_BYTES`], änderbar über
//! [`FileSink::with_max_total_bytes`]); die ältesten rotierten Dateien
//! weichen zuerst. Lässt sich die volle aktive Datei nicht wegrotieren
//! (z. B. volle Platte), wird **nicht** weiter angehängt: der Messwert
//! entfällt und zählt in [`FileSink::write_error_count`]; der nächste
//! Rotationsversuch folgt frühestens nach 30 Sekunden. `open()` selbst
//! rotiert und löscht nichts, damit ein Start nie auf eine große Altdatei
//! wartet; eine übergroße aktive Datei wird beim ersten Messwert rotiert und
//! behält dabei nur ihren neuesten Teil. Teilen sich zwei Prozesse ein
//! Verzeichnis, kann der zweite die Gesamtgrenze um etwa eine aktive Datei
//! überschreiten.
//!
//! # Nebenläufigkeit
//! [`FileSink`] ist `Send + Sync + Debug` (Vertrag A.3). Weil
//! `TelemetrySink::record` nur `&self` bekommt, hält `FileSink` seinen
//! gesamten veränderlichen Zustand (offene Datei, aktuelle Größe,
//! Rotationszähler) hinter einem `std::sync::Mutex`. Jeder Aufruf aus
//! jedem Thread nimmt diese eine Sperre für die Dauer des Schreibens bzw.
//! Rotierens.
//!
//! # Fehler
//! [`crate::error::ObserveFileError`] aus `open()`.
//! `TelemetrySink::record` und `::flush` geben `()` zurück
//! (Vertragsentscheidung, siehe [`harw_observe::TelemetrySink`]); interne
//! I/O- oder Serialisierungsfehler während des Schreibens oder Rotierens
//! werden verworfen (samt dem Messwert, wenn er nicht mehr geschrieben
//! werden konnte) und in einem eigenen Zähler
//! ([`FileSink::write_error_count`]) erfasst, statt die beobachtete
//! Operation scheitern zu lassen.
//!
//! # Examples
//! ```rust,no_run
//! use harw_observe::{Cardinality, MetricKey, MetricKind, MetricValue, TelemetrySink, Unit};
//! use harw_observe_file::FileSink;
//! use std::path::Path;
//!
//! let sink = FileSink::open(Path::new("/var/lib/harwness/telemetry"), 10 * 1024 * 1024)
//!     .expect("Verzeichnis beschreibbar");
//! const KEY: MetricKey = MetricKey {
//!     name: "jobs_completed_total",
//!     kind: MetricKind::Counter,
//!     unit: Unit::Count,
//!     labels: &[],
//!     cardinality: Cardinality::Single,
//! };
//! sink.record(&KEY, MetricValue::Count(1), &[]);
//! sink.flush();
//! ```

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use harw_observe::{
    Cardinality, FieldName, FieldValue, MetricKey, MetricKind, MetricValue, TelemetrySink, Unit,
};
use serde::Serialize;

use crate::error::ObserveFileError;

const ACTIVE_FILE_NAME: &str = "active.jsonl";
const ROTATED_PREFIX: &str = "rotated-";
const ROTATED_SUFFIX: &str = ".jsonl";
const DIGEST_SUFFIX: &str = ".blake3";

/// Länge einer `.blake3`-Beidatei: der Digest als Hex-Text.
const DIGEST_FILE_BYTES: u64 = 64;

/// Vorgabe für die Gesamtgröße eines Telemetrie-Verzeichnisses: aktive
/// Datei, rotierte Dateien und Beidateien zusammen.
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

/// Wartezeit nach einer gescheiterten Rotation. Ohne sie löste auf einer
/// vollen Platte jeder einzelne Messwert einen neuen Versuch aus.
const ROTATE_RETRY: Duration = Duration::from_secs(30);

/// Ein anhängender JSONL-Sink unter dem harw-Home, mit Größenrotation.
#[derive(Debug)]
pub struct FileSink {
    dir: PathBuf,
    max_bytes: u64,
    /// Harte Obergrenze für alle Dateien dieses Sinks zusammen.
    max_total_bytes: u64,
    /// Obergrenze rotierter Dateien (Retention-Klasse `telemetry_rotated`);
    /// `None` = keine Grenze der Anzahl, nur `max_total_bytes`.
    max_rotated_files: Option<usize>,
    state: Mutex<FileSinkState>,
    write_errors: AtomicU64,
}

/// Der veränderliche Teil von [`FileSink`], hinter einem `Mutex`, weil
/// `TelemetrySink::record` nur `&self` bekommt (Vertrag A.3).
#[derive(Debug)]
struct FileSinkState {
    file: File,
    size: u64,
    next_sequence: u64,
    /// `Some(_)` nach einer gescheiterten Rotation: vorher kein neuer Versuch.
    retry_at: Option<Instant>,
}

/// Eine JSONL-Zeile: ein einzelner `record()`-Aufruf.
///
/// Rein intern — `MetricKey`/`MetricValue`/`FieldValue` aus `harw-observe`
/// tragen bewusst keine Serde-Ableitung (Vertrag A.2/A.1 sind reine
/// Werttypen ohne Wire-Anspruch), daher baut dieser Sink seine eigene,
/// serialisierbare Abbildung.
#[derive(Serialize)]
struct JsonlRecord {
    timestamp: String,
    metric: &'static str,
    kind: &'static str,
    unit: &'static str,
    cardinality: String,
    value: JsonlValue,
    labels: Vec<(String, JsonlValue)>,
}

/// Serialisierbare Abbildung eines [`harw_observe::FieldValue`] oder
/// [`harw_observe::MetricValue`], rein intern für [`JsonlRecord`].
#[derive(Serialize)]
#[serde(untagged)]
enum JsonlValue {
    I64(i64),
    U64(u64),
    F64(f64),
    Bool(bool),
    Str(String),
}

impl FileSink {
    /// Öffnet oder legt den Sink unter `dir` an.
    ///
    /// # Description
    /// Legt `dir` an, falls es fehlt, und öffnet die aktive Datei
    /// (`active.jsonl`) anhängend — vorhandener Inhalt aus einem früheren
    /// Prozess bleibt erhalten. Vorhandene rotierte Dateien im Verzeichnis
    /// bestimmen die nächste Rotationsnummer, damit ein Neustart keine
    /// Dateien überschreibt. Es gilt sofort die Gesamtgrenze
    /// [`DEFAULT_MAX_TOTAL_BYTES`]; `open` selbst rotiert und löscht aber
    /// nichts (siehe Moduldoku, „Grenzen").
    ///
    /// # Arguments
    /// - `dir` (`&Path`): Zielverzeichnis für aktive und rotierte Dateien.
    /// - `max_bytes` (`u64`): Größenschwelle, ab der die aktive Datei nach
    ///   einem Schreibvorgang rotiert wird. Ein Wert von `0` wird als `1`
    ///   behandelt, damit jeder Schreibvorgang sofort rotiert statt
    ///   endlos zu wachsen; mehr als ein Viertel der Gesamtgrenze ist nicht
    ///   möglich.
    ///
    /// # Returns
    /// Der geöffnete `FileSink`, bereit für `record()`.
    ///
    /// # Errors
    /// [`ObserveFileError::Open`], wenn das Verzeichnis nicht angelegt
    /// oder die aktive Datei nicht geöffnet bzw. ihre Metadaten nicht
    /// gelesen werden können.
    ///
    /// # Examples
    /// ```rust,no_run
    /// use harw_observe_file::FileSink;
    /// use std::path::Path;
    /// let sink = FileSink::open(Path::new("/tmp/harw-telemetry"), 1_048_576).unwrap();
    /// ```
    pub fn open(dir: &Path, max_bytes: u64) -> Result<Self, ObserveFileError> {
        fs::create_dir_all(dir).map_err(|source| ObserveFileError::Open {
            path: dir.display().to_string(),
            source,
        })?;

        let next_sequence = next_rotation_sequence(dir);

        let active_path = dir.join(ACTIVE_FILE_NAME);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_path)
            .map_err(|source| ObserveFileError::Open {
                path: active_path.display().to_string(),
                source,
            })?;
        let size = file
            .metadata()
            .map_err(|source| ObserveFileError::Open {
                path: active_path.display().to_string(),
                source,
            })?
            .len();

        Ok(Self {
            dir: dir.to_path_buf(),
            max_bytes: max_bytes.min(DEFAULT_MAX_TOTAL_BYTES / 4).max(1),
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_rotated_files: None,
            state: Mutex::new(FileSinkState {
                file,
                size,
                next_sequence,
                retry_at: None,
            }),
            write_errors: AtomicU64::new(0),
        })
    }

    /// Setzt die Gesamtgrenze in Bytes statt [`DEFAULT_MAX_TOTAL_BYTES`].
    ///
    /// # Description
    /// Zählt aktive Datei, rotierte Dateien und Beidateien zusammen. Sofort
    /// und nach jeder Rotation weichen die ältesten Paare, bis Platz für eine
    /// volle aktive Datei bleibt. Die Grenze ist hart: passt selbst die
    /// neueste rotierte Datei nicht, wird auch sie entfernt. Eine Einstellung
    /// „unbegrenzt" gibt es bewusst nicht. Vor
    /// [`Self::with_max_rotated_files`] aufrufen: jene Methode räumt mit der
    /// Gesamtgrenze auf, die in dem Moment gilt.
    ///
    /// # Arguments
    /// - `max` (`u64`): Gesamtgrenze; die Rotationsschwelle sinkt auf
    ///   höchstens ein Viertel davon (mindestens `1`).
    ///
    /// # Returns
    /// Der Sink mit gesetzter Gesamtgrenze.
    #[must_use]
    pub fn with_max_total_bytes(mut self, max: u64) -> Self {
        self.max_total_bytes = max;
        self.max_bytes = self.max_bytes.min(max / 4).max(1);
        self.prune();
        self
    }

    /// Begrenzt die Zahl rotierter Dateien (Retention-Hook).
    ///
    /// # Description
    /// Nach jeder Rotation (und sofort beim Setzen) werden die ältesten
    /// `rotated-*.jsonl` samt ihrer `.blake3`-Beidatei als Paar entfernt, bis
    /// höchstens `max` Paare übrig sind. Die aktive Datei wird nie berührt;
    /// ein Paar wird nie halb gelöscht (erst Datei, dann Beidatei; eine
    /// verwaiste Beidatei räumt der nächste Lauf ab). `max` wird auf
    /// mindestens `1` angehoben. Das Aufräumen läuft unter der
    /// Sink-Sperre, ist aber ein einzelnes `read_dir` plus wenige `unlink`s
    /// und nur nach einer (seltenen) Rotation aktiv.
    ///
    /// # Arguments
    /// - `max` (`Option<usize>`): `None` hebt nur die Grenze der Anzahl auf;
    ///   die Gesamtgrenze in Bytes gilt weiter.
    ///
    /// # Returns
    /// Der Sink mit gesetztem Limit.
    #[must_use]
    pub fn with_max_rotated_files(mut self, max: Option<usize>) -> Self {
        self.max_rotated_files = max.map(|m| m.max(1));
        if self.max_rotated_files.is_some() {
            self.prune();
        }
        self
    }

    /// Anzahl der intern behandelten Schreib-, Serialisierungs- oder
    /// Rotationsfehler seit `open()`.
    ///
    /// # Returns
    /// Die kumulierte Fehlerzahl (Vertrag A.3, zweite Festlegung:
    /// `record`/`flush` scheitern nie sichtbar, zählen aber intern).
    ///
    /// # Examples
    /// ```rust,no_run
    /// use harw_observe_file::FileSink;
    /// use std::path::Path;
    /// let sink = FileSink::open(Path::new("/tmp/harw-telemetry-2"), 1_048_576).unwrap();
    /// assert_eq!(sink.write_error_count(), 0);
    /// ```
    #[must_use]
    pub fn write_error_count(&self) -> u64 {
        self.write_errors.load(Ordering::Relaxed)
    }

    /// Räumt rotierte Dateien auf; für die aktive Datei bleibt immer Platz
    /// in Höhe von `max_bytes` frei. Ein Fehlschlag wird gezählt.
    fn prune(&self) {
        let budget = self.max_total_bytes.saturating_sub(self.max_bytes);
        if !prune_rotated_pairs(&self.dir, self.max_rotated_files, budget) {
            self.write_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Schreibt `line` an die aktive Datei an und rotiert bei Bedarf.
    ///
    /// Passt die Zeile nicht mehr und scheitert die Rotation, wird nichts
    /// geschrieben: nur so bleibt die Größengrenze hart.
    fn write_record(&self, line: &[u8]) -> Result<(), ObserveFileError> {
        let mut state = self.lock_state();
        let len = line.len() as u64;
        if state.size > 0 && state.size.saturating_add(len) > self.max_bytes {
            if state.retry_at.is_some_and(|at| at > Instant::now()) {
                return Err(rotate_error(
                    &self.dir.join(ACTIVE_FILE_NAME),
                    io::Error::other("rotation pending"),
                ));
            }
            // Altdatei eines früheren Prozesses: nur den neuesten Teil behalten.
            let trim = state.size > self.max_bytes.saturating_mul(2);
            self.rotate_locked(&mut state, trim)?;
        }
        if let Err(source) = state.file.write_all(line) {
            // Ein Teil der Zeile kann schon in der Datei stehen.
            if let Ok(meta) = state.file.metadata() {
                state.size = meta.len();
            }
            return Err(ObserveFileError::Open {
                path: self.dir.join(ACTIVE_FILE_NAME).display().to_string(),
                source,
            });
        }
        state.size = state.size.saturating_add(len);
        if state.size >= self.max_bytes {
            self.rotate_locked(&mut state, false)?;
        }
        Ok(())
    }

    /// Verschiebt den Inhalt der aktiven Datei in die nächste rotierte Datei,
    /// öffnet eine neue aktive Datei, räumt auf und schreibt zuletzt die
    /// `.blake3`-Beidatei.
    ///
    /// Mit `trim` kommen nur die letzten `max_bytes` in die rotierte Datei.
    /// Die Beidatei folgt erst, wenn die neue aktive Datei offen ist: scheitert
    /// sie, schreibt der Sink trotzdem nicht in die rotierte Datei weiter.
    fn rotate_locked(&self, state: &mut FileSinkState, trim: bool) -> Result<(), ObserveFileError> {
        let active_path = self.dir.join(ACTIVE_FILE_NAME);
        state
            .file
            .flush()
            .map_err(|source| rotate_error(&active_path, source))?;
        state.retry_at = Some(Instant::now() + ROTATE_RETRY);

        // Ein anderer Prozess im selben Verzeichnis kann inzwischen rotiert
        // haben; dessen Dateien nie überschreiben.
        let sequence = state.next_sequence.max(next_rotation_sequence(&self.dir));
        state.next_sequence = sequence.saturating_add(1);
        let rotated_path = self
            .dir
            .join(format!("{ROTATED_PREFIX}{sequence:010}{ROTATED_SUFFIX}"));
        if fs::symlink_metadata(&rotated_path).is_ok() {
            return Err(rotate_error(
                &rotated_path,
                io::Error::from(io::ErrorKind::AlreadyExists),
            ));
        }

        let moved = if trim {
            move_tail(&active_path, &rotated_path, self.max_bytes)
        } else {
            fs::rename(&active_path, &rotated_path)
        };
        let rotated = match moved {
            Ok(()) => true,
            // Ein anderer Prozess hat die aktive Datei schon wegrotiert.
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(source) => return Err(rotate_error(&active_path, source)),
        };

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_path)
            .map_err(|source| rotate_error(&active_path, source))?;
        let size = file
            .metadata()
            .map_err(|source| rotate_error(&active_path, source))?
            .len();
        state.file = file;
        state.size = size;
        state.retry_at = None;

        self.prune();
        if rotated {
            write_digest(&rotated_path)?;
        }
        Ok(())
    }

    /// Nimmt die interne Sperre; bei Vergiftung (ein anderer Thread ist
    /// unter Halten der Sperre panisch geworden) wird der zuletzt bekannte
    /// Zustand trotzdem übernommen, damit ein einzelner Panik-Aufrufer
    /// nicht jeden künftigen `record()`-Aufruf blockiert.
    fn lock_state(&self) -> std::sync::MutexGuard<'_, FileSinkState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl TelemetrySink for FileSink {
    fn record(&self, key: &MetricKey, value: MetricValue, labels: &[(FieldName, FieldValue)]) {
        let record = build_jsonl_record(key, value, labels);
        let Ok(mut line) = serde_json::to_vec(&record) else {
            self.write_errors.fetch_add(1, Ordering::Relaxed);
            return;
        };
        line.push(b'\n');

        if self.write_record(&line).is_err() {
            self.write_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn flush(&self) {
        // Kein `mut`: `File::sync_all` nimmt `&self`, der Zustand wird hier
        // nur gelesen.
        let state = self.lock_state();
        if state.file.sync_all().is_err() {
            self.write_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn name(&self) -> &'static str {
        "file"
    }
}

/// Baut die serialisierbare Zeile für einen `record()`-Aufruf.
///
/// Liest die Systemuhr über `jiff::Timestamp::now()`: `record()` ist eine
/// I/O-tragende Sink-Methode ohne injizierbaren `now`-Parameter (die
/// Trait-Signatur ist in Vertrag A.3 eingefroren), keine "reine Funktion"
/// im Sinn der Zeit-Doktrin im Kopfteil von `docs/design/build-history.md`.
fn build_jsonl_record(
    key: &MetricKey,
    value: MetricValue,
    labels: &[(FieldName, FieldValue)],
) -> JsonlRecord {
    JsonlRecord {
        timestamp: jiff::Timestamp::now().to_string(),
        metric: key.name,
        kind: metric_kind_str(key.kind),
        unit: unit_str(key.unit),
        cardinality: cardinality_string(key.cardinality),
        value: metric_value_to_jsonl(value),
        labels: labels
            .iter()
            .map(|(name, value)| (name.as_str().to_owned(), field_value_to_jsonl(value)))
            .collect(),
    }
}

fn metric_kind_str(kind: MetricKind) -> &'static str {
    match kind {
        MetricKind::Counter => "counter",
        MetricKind::Gauge => "gauge",
        MetricKind::Histogram => "histogram",
    }
}

fn unit_str(unit: Unit) -> &'static str {
    match unit {
        Unit::Count => "count",
        Unit::Bytes => "bytes",
        Unit::Seconds => "seconds",
        Unit::Ratio => "ratio",
        Unit::Tokens => "tokens",
        Unit::Celsius => "celsius",
    }
}

fn cardinality_string(cardinality: Cardinality) -> String {
    match cardinality {
        Cardinality::Bounded(limit) => format!("bounded:{limit}"),
        Cardinality::Single => "single".to_owned(),
    }
}

fn metric_value_to_jsonl(value: MetricValue) -> JsonlValue {
    match value {
        MetricValue::Count(v) => JsonlValue::U64(v),
        MetricValue::Gauge(v) => JsonlValue::F64(v),
        MetricValue::Observation(v) => JsonlValue::F64(v),
    }
}

fn field_value_to_jsonl(value: &FieldValue) -> JsonlValue {
    match value {
        FieldValue::Str(s) => JsonlValue::Str((*s).to_owned()),
        FieldValue::Owned(s) => JsonlValue::Str(s.to_owned()),
        FieldValue::I64(v) => JsonlValue::I64(*v),
        FieldValue::U64(v) => JsonlValue::U64(*v),
        FieldValue::F64(v) => JsonlValue::F64(*v),
        FieldValue::Bool(v) => JsonlValue::Bool(*v),
    }
}

/// Bestimmt die nächste freie Rotationsnummer, indem das Verzeichnis nach
/// vorhandenen `rotated-*.jsonl`-Dateien durchsucht wird — ein Neustart
/// über demselben Verzeichnis darf keine bestehende Datei überschreiben.
fn next_rotation_sequence(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut max_seen: Option<u64> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(digits) = name
            .strip_prefix(ROTATED_PREFIX)
            .and_then(|rest| rest.strip_suffix(ROTATED_SUFFIX))
        else {
            continue;
        };
        if let Ok(seq) = digits.parse::<u64>() {
            max_seen = Some(max_seen.map_or(seq, |m| m.max(seq)));
        }
    }
    max_seen.map_or(0, |m| m.saturating_add(1))
}

/// Baut den Rotationsfehler mit dem betroffenen Pfad.
fn rotate_error(path: &Path, source: io::Error) -> ObserveFileError {
    ObserveFileError::Rotate {
        path: path.display().to_string(),
        source,
    }
}

/// Schreibt die `.blake3`-Beidatei zu `rotated`. Fehlt die Datei (das
/// Aufräumen hat sie schon entfernt), passiert nichts.
fn write_digest(rotated: &Path) -> Result<(), ObserveFileError> {
    let contents = match fs::read(rotated) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(rotate_error(rotated, source)),
    };
    let digest = blake3::hash(&contents);
    let digest_path = PathBuf::from(format!("{}{DIGEST_SUFFIX}", rotated.display()));
    fs::write(&digest_path, digest.to_hex().as_bytes())
        .map_err(|source| rotate_error(&digest_path, source))
}

/// Verschiebt höchstens die letzten `max_bytes` von `active` nach `rotated`
/// und leert `active`.
///
/// Übernommen werden nur ganze Zeilen; der angeschnittene Anfang entfällt.
/// `rotated` darf noch nicht existieren. Scheitert das Schreiben oder das
/// Leeren, wird `rotated` wieder entfernt und `active` bleibt unverändert.
fn move_tail(active: &Path, rotated: &Path, max_bytes: u64) -> io::Result<()> {
    let mut source = File::open(active)?;
    let start = source.metadata()?.len().saturating_sub(max_bytes);
    source.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    source.take(max_bytes).read_to_end(&mut tail)?;
    let first_line = if start == 0 {
        0
    } else {
        tail.iter()
            .position(|byte| *byte == b'\n')
            .map_or(tail.len(), |newline| newline + 1)
    };

    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(rotated)?;
    let moved = target
        .write_all(&tail[first_line..])
        .and_then(|()| OpenOptions::new().write(true).open(active))
        .and_then(|file| file.set_len(0));
    if moved.is_err() {
        drop(target);
        // Nur die eben selbst angelegte Datei; ihr Rest wäre unvollständig
        // oder doppelt.
        let _ = fs::remove_file(rotated);
    }
    moved
}

/// Entfernt die ältesten rotierten Paare (`rotated-N.jsonl` + `.blake3`),
/// bis höchstens `max_files` Paare mit zusammen höchstens `max_bytes` übrig
/// sind, sowie verwaiste Beidateien.
///
/// Gezählt wird von der neuesten Datei an; ab der ersten, die eine der
/// Grenzen verletzt, weichen sie und alle älteren. Eine noch fehlende
/// Beidatei zählt mit ihrer festen Länge, weil sie direkt nach dem Aufräumen
/// entsteht.
///
/// Gibt `false` zurück, wenn ein Löschen, das Lesen des Verzeichnisses oder
/// einer Dateigröße scheiterte (ein verschwundener Eintrag ist kein Fehler).
/// Rührt nur Namen nach dem Muster `rotated-<ziffern>.jsonl[.blake3]` an,
/// also nie die aktive Datei.
fn prune_rotated_pairs(dir: &Path, max_files: Option<usize>, max_bytes: u64) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut ok = true;
    let mut data: BTreeMap<u64, u64> = BTreeMap::new();
    let mut sidecars: BTreeMap<u64, u64> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name
            .to_str()
            .and_then(|name| name.strip_prefix(ROTATED_PREFIX))
        else {
            continue;
        };
        let (digits, found) = if let Some(digits) = rest.strip_suffix(ROTATED_SUFFIX) {
            (digits, &mut data)
        } else if let Some(digits) = rest
            .strip_suffix(DIGEST_SUFFIX)
            .and_then(|r| r.strip_suffix(ROTATED_SUFFIX))
        {
            (digits, &mut sidecars)
        } else {
            continue;
        };
        let Ok(seq) = digits.parse::<u64>() else {
            continue;
        };
        match entry.metadata() {
            Ok(meta) => {
                found.insert(seq, meta.len());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {
                // Unbekannte Größe: nicht als leer verbuchen, sondern melden.
                ok = false;
            }
        }
    }
    let complete = ok;
    let remove = |path: PathBuf| match fs::remove_file(&path) {
        Ok(()) => true,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    };
    let mut kept_files = 0_usize;
    let mut kept_bytes = 0_u64;
    let mut over_limit = false;
    for (seq, bytes) in data.iter().rev() {
        let sidecar_bytes = sidecars.get(seq).copied().unwrap_or(DIGEST_FILE_BYTES);
        kept_files += 1;
        kept_bytes = kept_bytes
            .saturating_add(*bytes)
            .saturating_add(sidecar_bytes);
        over_limit |= max_files.is_some_and(|max| kept_files > max) || kept_bytes > max_bytes;
        if !over_limit {
            continue;
        }
        let base = dir.join(format!("{ROTATED_PREFIX}{seq:010}{ROTATED_SUFFIX}"));
        let sidecar = PathBuf::from(format!("{}{DIGEST_SUFFIX}", base.display()));
        // Erst die Datei, dann die Beidatei: bricht es dazwischen ab, bleibt
        // nur eine verwaiste Beidatei, die der nächste Lauf entfernt.
        if remove(base) {
            ok &= remove(sidecar);
        } else {
            ok = false;
        }
    }
    // Nur bei vollständiger Liste ist eine Beidatei sicher verwaist.
    for seq in sidecars.keys() {
        if complete && !data.contains_key(seq) {
            let sidecar = dir.join(format!(
                "{ROTATED_PREFIX}{seq:010}{ROTATED_SUFFIX}{DIGEST_SUFFIX}"
            ));
            ok &= remove(sidecar);
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use tempfile::tempdir;

    fn key(name: &'static str) -> MetricKey {
        MetricKey {
            name,
            kind: MetricKind::Counter,
            unit: Unit::Count,
            labels: &[],
            cardinality: Cardinality::Single,
        }
    }

    #[test]
    fn test_open_creates_directory_and_active_file() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let target = dir.path().join("nested");
        let sink = FileSink::open(&target, 1_048_576).map_err(ctx("FileSink öffnen"))?;
        assert!(target.join(ACTIVE_FILE_NAME).exists());
        assert_eq!(sink.name(), "file");
        Ok(())
    }

    #[test]
    fn test_record_appends_readable_jsonl_line() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1_048_576).map_err(ctx("FileSink öffnen"))?;
        sink.record(
            &key("jobs_total"),
            MetricValue::Count(3),
            &[(harw_observe::field!("host"), FieldValue::Str("a"))],
        );
        sink.flush();

        let contents = fs::read_to_string(dir.path().join(ACTIVE_FILE_NAME))
            .map_err(ctx("aktive Datei lesen"))?;
        let line = contents
            .lines()
            .next()
            .ok_or(crate::test_support::TestError::Missing("erste Zeile"))?;
        let parsed: serde_json::Value =
            serde_json::from_str(line).map_err(ctx("Zeile als JSON parsen"))?;
        assert_eq!(parsed["metric"], "jobs_total");
        assert_eq!(parsed["value"], 3);
        assert_eq!(parsed["labels"][0][0], "host");
        assert_eq!(parsed["labels"][0][1], "a");
        Ok(())
    }

    #[test]
    fn test_record_rotates_after_max_bytes_and_writes_digest_sidecar() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1).map_err(ctx("FileSink öffnen"))?;
        sink.record(&key("a"), MetricValue::Count(1), &[]);

        let rotated: Vec<_> = fs::read_dir(dir.path())
            .map_err(ctx("Verzeichnis lesen"))?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(ROTATED_PREFIX) && name.ends_with(ROTATED_SUFFIX))
            .collect();
        assert_eq!(
            rotated.len(),
            1,
            "expected exactly one rotated file, got {rotated:?}"
        );

        let rotated_path = dir.path().join(&rotated[0]);
        let digest_path = dir.path().join(format!("{}{DIGEST_SUFFIX}", rotated[0]));
        assert!(digest_path.exists());

        let expected_digest =
            blake3::hash(&fs::read(&rotated_path).map_err(ctx("rotierte Datei lesen"))?)
                .to_hex()
                .to_string();
        let stored_digest = fs::read_to_string(&digest_path).map_err(ctx("Digest-Datei lesen"))?;
        assert_eq!(stored_digest, expected_digest);

        let active_len = fs::metadata(dir.path().join(ACTIVE_FILE_NAME))
            .map_err(ctx("aktive Datei-Metadaten lesen"))?
            .len();
        assert_eq!(
            active_len, 0,
            "active file must be empty right after rotation"
        );
        Ok(())
    }

    #[test]
    fn test_open_resumes_sequence_after_restart() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        {
            let sink = FileSink::open(dir.path(), 1).map_err(ctx("FileSink öffnen"))?;
            sink.record(&key("a"), MetricValue::Count(1), &[]);
        }
        let sink2 = FileSink::open(dir.path(), 1).map_err(ctx("FileSink erneut öffnen"))?;
        sink2.record(&key("b"), MetricValue::Count(2), &[]);

        let mut sequences: Vec<u64> = fs::read_dir(dir.path())
            .map_err(ctx("Verzeichnis lesen"))?
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.strip_prefix(ROTATED_PREFIX)
                    .and_then(|rest| rest.strip_suffix(ROTATED_SUFFIX))
                    .and_then(|digits| digits.parse::<u64>().ok())
            })
            .collect();
        sequences.sort_unstable();
        assert_eq!(
            sequences,
            vec![0, 1],
            "sequence numbers must not collide across restarts"
        );
        Ok(())
    }

    #[test]
    fn test_write_error_count_starts_at_zero_and_stays_zero_on_success() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1_048_576).map_err(ctx("FileSink öffnen"))?;
        assert_eq!(sink.write_error_count(), 0);
        sink.record(&key("x"), MetricValue::Count(1), &[]);
        assert_eq!(sink.write_error_count(), 0);
        Ok(())
    }

    #[test]
    fn test_name_is_file() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1_048_576).map_err(ctx("FileSink öffnen"))?;
        assert_eq!(sink.name(), "file");
        Ok(())
    }

    fn rotated_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with(ROTATED_PREFIX))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn test_rotation_prunes_oldest_pair_and_respects_cap() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1)
            .map_err(ctx("FileSink öffnen"))?
            .with_max_rotated_files(Some(2));
        for i in 0..5 {
            sink.record(&key("a"), MetricValue::Count(i), &[]);
        }
        let names = rotated_names(dir.path());
        assert_eq!(
            names,
            vec![
                "rotated-0000000003.jsonl",
                "rotated-0000000003.jsonl.blake3",
                "rotated-0000000004.jsonl",
                "rotated-0000000004.jsonl.blake3",
            ]
        );
        assert!(dir.path().join(ACTIVE_FILE_NAME).exists());
        assert_eq!(sink.write_error_count(), 0);
        Ok(())
    }

    #[test]
    fn test_prune_never_touches_active_and_removes_orphan_sidecar() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        fs::write(dir.path().join(ACTIVE_FILE_NAME), b"live\n").map_err(ctx("active"))?;
        fs::write(dir.path().join("rotated-0000000001.jsonl.blake3"), b"x")
            .map_err(ctx("orphan"))?;
        for n in 2..4 {
            fs::write(dir.path().join(format!("rotated-{n:010}.jsonl")), b"d").map_err(ctx("d"))?;
            fs::write(
                dir.path().join(format!("rotated-{n:010}.jsonl.blake3")),
                b"s",
            )
            .map_err(ctx("s"))?;
        }
        assert!(prune_rotated_pairs(dir.path(), Some(1), u64::MAX));
        assert_eq!(
            rotated_names(dir.path()),
            vec![
                "rotated-0000000003.jsonl",
                "rotated-0000000003.jsonl.blake3"
            ]
        );
        assert_eq!(
            fs::read(dir.path().join(ACTIVE_FILE_NAME)).map_err(ctx("active lesen"))?,
            b"live\n"
        );
        Ok(())
    }

    #[test]
    fn test_sink_without_file_cap_keeps_every_rotated_file_below_the_total() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1).map_err(ctx("FileSink öffnen"))?;
        for i in 0..3 {
            sink.record(&key("a"), MetricValue::Count(i), &[]);
        }
        assert_eq!(rotated_names(dir.path()).len(), 6);
        Ok(())
    }

    #[test]
    fn test_zero_cap_is_treated_as_one() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1)
            .map_err(ctx("FileSink öffnen"))?
            .with_max_rotated_files(Some(0));
        sink.record(&key("a"), MetricValue::Count(1), &[]);
        sink.record(&key("a"), MetricValue::Count(2), &[]);
        assert_eq!(rotated_names(dir.path()).len(), 2);
        Ok(())
    }

    /// Name und Länge jeder Datei in `dir`, nach Namen sortiert.
    fn file_sizes(dir: &Path) -> TestResult<Vec<(String, u64)>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir).map_err(ctx("Verzeichnis lesen"))? {
            let entry = entry.map_err(ctx("Eintrag lesen"))?;
            let len = entry.metadata().map_err(ctx("Metadaten lesen"))?.len();
            files.push((entry.file_name().to_string_lossy().into_owned(), len));
        }
        files.sort();
        Ok(files)
    }

    #[test]
    fn test_total_size_stays_below_the_limit_and_keeps_the_newest_record() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1_000)
            .map_err(ctx("FileSink öffnen"))?
            .with_max_total_bytes(4_000);
        for i in 0..400 {
            sink.record(&key("a"), MetricValue::Count(i), &[]);
            let files = file_sizes(dir.path())?;
            let total: u64 = files.iter().map(|(_, len)| len).sum();
            assert!(total <= 4_000, "{total} bytes after record {i}: {files:?}");
        }
        let mut newest_found = false;
        for (name, _) in file_sizes(dir.path())? {
            let text = fs::read_to_string(dir.path().join(name)).map_err(ctx("Datei lesen"))?;
            newest_found |= text.contains("\"value\":399,");
        }
        assert!(newest_found, "the newest record must survive");
        assert!(!rotated_names(dir.path()).is_empty());
        assert_eq!(sink.write_error_count(), 0);
        Ok(())
    }

    #[test]
    fn test_prune_by_bytes_removes_even_the_newest_oversized_file() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        for n in 1..4 {
            fs::write(dir.path().join(format!("rotated-{n:010}.jsonl")), [b'x'; 100])
                .map_err(ctx("rotierte Datei anlegen"))?;
        }
        // Je Datei 100 Bytes plus die noch fehlende Beidatei (64).
        assert!(prune_rotated_pairs(dir.path(), None, 328));
        assert_eq!(
            rotated_names(dir.path()),
            vec!["rotated-0000000002.jsonl", "rotated-0000000003.jsonl"]
        );
        assert!(prune_rotated_pairs(dir.path(), None, 163));
        assert!(rotated_names(dir.path()).is_empty());
        Ok(())
    }

    #[test]
    fn test_oversized_leftover_is_trimmed_on_the_first_record_only() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let active = dir.path().join(ACTIVE_FILE_NAME);
        let old: String = (0..400).map(|n| format!("{{\"n\":{n}}}\n")).collect();
        assert!(old.len() > 2_000);
        fs::write(&active, &old).map_err(ctx("Altdatei anlegen"))?;

        let sink = FileSink::open(dir.path(), 1_000).map_err(ctx("FileSink öffnen"))?;
        assert_eq!(
            fs::read_to_string(&active).map_err(ctx("Altdatei lesen"))?,
            old,
            "open must not touch the old file"
        );
        assert!(rotated_names(dir.path()).is_empty());

        sink.record(&key("a"), MetricValue::Count(1), &[]);
        assert_eq!(
            rotated_names(dir.path()),
            vec![
                "rotated-0000000000.jsonl",
                "rotated-0000000000.jsonl.blake3"
            ]
        );
        let rotated = fs::read_to_string(dir.path().join("rotated-0000000000.jsonl"))
            .map_err(ctx("rotierte Datei lesen"))?;
        assert!(rotated.len() <= 1_000);
        assert!(old.ends_with(&rotated));
        assert!(rotated.starts_with("{\"n\":"), "{rotated}");
        assert!(rotated.ends_with("{\"n\":399}\n"), "{rotated}");
        let digest = fs::read_to_string(dir.path().join("rotated-0000000000.jsonl.blake3"))
            .map_err(ctx("Digest-Datei lesen"))?;
        assert_eq!(digest, blake3::hash(rotated.as_bytes()).to_hex().to_string());

        let fresh = fs::read_to_string(&active).map_err(ctx("aktive Datei lesen"))?;
        assert_eq!(fresh.lines().count(), 1);
        assert_eq!(sink.write_error_count(), 0);
        Ok(())
    }

    #[test]
    fn test_failed_rotation_drops_records_instead_of_growing() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1).map_err(ctx("FileSink öffnen"))?;
        // Die höchste Nummer ist vergeben: es gibt kein freies Ziel mehr.
        fs::create_dir(dir.path().join(format!("rotated-{}.jsonl", u64::MAX)))
            .map_err(ctx("Rotationsziel belegen"))?;
        for i in 0..5 {
            sink.record(&key("a"), MetricValue::Count(i), &[]);
        }
        let active = fs::read_to_string(dir.path().join(ACTIVE_FILE_NAME))
            .map_err(ctx("aktive Datei lesen"))?;
        assert_eq!(active.lines().count(), 1, "{active}");
        assert_eq!(sink.write_error_count(), 5);
        assert!(sink.lock_state().retry_at.is_some());
        Ok(())
    }

    #[test]
    fn test_move_tail_never_replaces_an_existing_target() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let active = dir.path().join(ACTIVE_FILE_NAME);
        let target = dir.path().join("rotated-0000000000.jsonl");
        fs::write(&active, b"one\ntwo\n").map_err(ctx("aktive Datei anlegen"))?;
        fs::write(&target, b"other\n").map_err(ctx("Ziel anlegen"))?;
        assert!(move_tail(&active, &target, 5).is_err());
        assert_eq!(
            fs::read(&active).map_err(ctx("aktive Datei lesen"))?,
            b"one\ntwo\n"
        );
        assert_eq!(fs::read(&target).map_err(ctx("Ziel lesen"))?, b"other\n");
        Ok(())
    }

    #[test]
    fn test_rotation_skips_numbers_taken_after_open() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1).map_err(ctx("FileSink öffnen"))?;
        for n in [0, 7] {
            fs::write(dir.path().join(format!("rotated-{n:010}.jsonl")), b"other\n")
                .map_err(ctx("fremde Rotation anlegen"))?;
        }
        sink.record(&key("a"), MetricValue::Count(1), &[]);
        for n in [0, 7] {
            assert_eq!(
                fs::read(dir.path().join(format!("rotated-{n:010}.jsonl")))
                    .map_err(ctx("fremde Rotation lesen"))?,
                b"other\n"
            );
        }
        assert!(dir.path().join("rotated-0000000008.jsonl").exists());
        assert_eq!(sink.write_error_count(), 0);
        Ok(())
    }

    #[test]
    fn test_active_file_moved_by_another_process_is_not_an_error() -> TestResult {
        let dir = tempdir().map_err(ctx("Temp-Verzeichnis anlegen"))?;
        let sink = FileSink::open(dir.path(), 1).map_err(ctx("FileSink öffnen"))?;
        let active = dir.path().join(ACTIVE_FILE_NAME);
        fs::rename(&active, dir.path().join("rotated-0000000000.jsonl"))
            .map_err(ctx("fremde Rotation"))?;
        sink.record(&key("a"), MetricValue::Count(1), &[]);
        assert!(active.exists());
        sink.record(&key("a"), MetricValue::Count(2), &[]);
        assert_eq!(
            rotated_names(dir.path()),
            vec![
                "rotated-0000000000.jsonl",
                "rotated-0000000002.jsonl",
                "rotated-0000000002.jsonl.blake3"
            ]
        );
        assert_eq!(sink.write_error_count(), 0);
        Ok(())
    }

    #[test]
    fn test_file_sink_is_send_sync_debug() {
        fn assert_bounds<T: Send + Sync + std::fmt::Debug>() {}
        assert_bounds::<FileSink>();
    }
}
