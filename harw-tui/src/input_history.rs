//! Persistente Eingabe-Historie der TUI.
//!
//! # Verantwortlichkeit
//! Dieses Modul besitzt genau eine Aufgabe: die abgesendeten Eingaben über
//! Sitzungsgrenzen hinweg aufzubewahren, damit sie beim nächsten Start wieder
//! mit den Pfeiltasten erreichbar sind. Es kennt weder den [`crate::input_editor::InputEditor`]
//! noch dessen Navigationszustand — es lädt und hängt an, sonst nichts.
//!
//! # Schlüsseltypen
//! - [`InputHistoryStore`] — Dateizugriff auf `<harw-home>/input_history`,
//!   in einem abgeschirmten Projekt auf `input_history` seines Teils
//!
//! # Abgeschirmte Projekte
//! [`InputHistoryStore::for_context`] wählt den Ort nach dem aufgelösten
//! Projekt-Gedächtnis. Ein abgeschirmtes Projekt liest und schreibt nur die
//! Historie seines eigenen Teils, nie die des Homes. Vor jedem Zugriff wird der
//! Teil erneut geprüft; ist er gesperrt oder gelöscht, geschieht nichts, und
//! sein Verzeichnis entsteht nicht neu. Protokolle nennen den Teil nicht.
//!
//! # Format
//! Eine Zeile je Eintrag, älteste zuerst. Innerhalb eines Eintrags werden
//! Backslash und Zeilenumbruch escaped (`\\` und `\n`), damit ein mehrzeiliger
//! Prompt eine Zeile bleibt und beim Laden unverfälscht zurückkommt.
//!
//! # Größe
//! Zwischen zwei Starts wächst die Datei nur um neue Eingaben. Beim Laden wird
//! eine Datei mit mehr Einträgen als der Obergrenze atomar auf die jüngsten
//! gekürzt. Die Grenze zählt Einträge, nicht Bytes.
//!
//! # Nebenläufigkeit
//! [`InputHistoryStore`] hält nur Pfad und Obergrenze und ist `Send + Sync`.
//! Mehrere harw-Instanzen dürfen dieselbe Datei benutzen. Anhängen und Kürzen
//! sperren sie dafür gegeneinander (`flock` auf der Datei selbst): Wer nach dem
//! Warten eine inzwischen ersetzte Datei hält, öffnet die neue. Das Kürzen
//! wartet nie, sondern überlässt die Arbeit dem nächsten Start; das Anhängen
//! wartet höchstens auf ein laufendes Kürzen oder einen anderen Eintrag.
//!
//! Zwei Grenzen bleiben: Eine laufende ältere harw-Fassung sperrt nicht, ihr
//! Eintrag kann im Augenblick der Ersetzung verloren gehen. Und ein
//! Dateisystem ohne Sperren wird weiter beschrieben, aber nicht gekürzt.
//!
//! # Fehler
//! Das Modul gibt keine Fehler nach außen. Ein nicht lesbares Home, eine
//! fehlende Datei oder ein fehlgeschlagener Schreibvorgang werden protokolliert
//! und führen zu einer leeren beziehungsweise nicht fortgeschriebenen Historie.
//! Eine kaputte Historie darf die TUI nie am Starten hindern.
//!
//! # Beispiele
//! ```ignore
//! use harw_tui::input_history::InputHistoryStore;
//!
//! let store = InputHistoryStore::open(1000);
//! let entries = store.load();
//! store.append("cargo test");
//! ```

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use harw_fsutil::{AtomicWriteOptions, write_atomic};
use harw_home::{ProjectMemoryContext, ProjectMemoryState, ResolvedHomeContext};

/// Wie oft [`InputHistoryStore::append`] eine inzwischen ersetzte Datei neu
/// öffnet.
const MAX_OPEN_ATTEMPTS: u32 = 8;

/// Dateigestützte Eingabe-Historie.
///
/// # Beschreibung
/// Kapselt Pfad und Obergrenze der persistenten Historie. Ein Store ohne Pfad
/// (weil das harw-Home nicht ermittelbar war) verhält sich wie eine leere,
/// nicht schreibbare Historie — jede Operation bleibt dann folgenlos.
///
/// # Felder
/// - `path` (`Option<PathBuf>`): Ziel-Datei, `None` bei unbekanntem Home.
/// - `cap` (`usize`): wie viele Einträge [`Self::load`] höchstens zurückgibt
///   und in der Datei stehen lässt. `0` lässt die Datei unberührt.
/// - `part` (`Option<ProjectMemoryContext>`): nur für die Historie eines
///   abgeschirmten Teils; wird vor jedem Zugriff erneut geprüft.
#[derive(Clone)]
pub(crate) struct InputHistoryStore {
    path: Option<PathBuf>,
    cap: usize,
    part: Option<ProjectMemoryContext>,
}

// Von Hand, weil Pfad und Kontext einen abgeschirmten Teil nennen würden.
impl std::fmt::Debug for InputHistoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputHistoryStore")
            .field("path", &self.path.as_ref().filter(|_| self.part.is_none()))
            .field("cap", &self.cap)
            .field("part", &self.part.is_some())
            .finish()
    }
}

impl InputHistoryStore {
    /// Keep a composer's submitted lines in its editor only.
    pub(crate) fn transient(cap: usize) -> Self {
        Self {
            path: None,
            cap,
            part: None,
        }
    }

    /// Open history in the home selected by the runtime (including `--home`).
    pub(crate) fn at_home(home: &std::path::Path, cap: usize) -> Self {
        Self {
            path: Some(harw_home::paths::input_history_path(home)),
            cap,
            part: None,
        }
    }

    /// Wählt die Historie nach dem aufgelösten Projekt-Gedächtnis.
    ///
    /// # Beschreibung
    /// Ein normales Projekt benutzt die Historie des Homes, ein abgeschirmtes
    /// nur die seines Teils. Ohne Kontext, gesperrt oder nicht prüfbar bleibt
    /// die Historie flüchtig: Es gibt keinen Rückfall auf die des Homes.
    ///
    /// # Argumente
    /// - `context` (`Option<&ResolvedHomeContext>`): der Kontext der Montage.
    /// - `cap` (`usize`): Obergrenze der beim Laden zurückgegebenen Einträge.
    pub(crate) fn for_context(context: Option<&ResolvedHomeContext>, cap: usize) -> Self {
        let Some(context) = context else {
            return Self::transient(cap);
        };
        match context.memory.state() {
            ProjectMemoryState::Ordinary => Self::at_home(&context.home, cap),
            ProjectMemoryState::Isolated => match context.memory.part_layout() {
                Some(layout) => Self {
                    path: Some(layout.input_history),
                    cap,
                    part: Some(context.memory.clone()),
                },
                None => Self::transient(cap),
            },
            ProjectMemoryState::Locked(_) | ProjectMemoryState::Unavailable(_) => {
                Self::transient(cap)
            }
        }
    }

    // Die Datei, wenn sie jetzt benutzt werden darf.
    fn usable_path(&self) -> Option<&Path> {
        if let Some(part) = &self.part
            && part.recheck().is_err()
        {
            tracing::warn!("tui.input_history.part_unavailable");
            return None;
        }
        self.path.as_deref()
    }

    // Protokolliert einen Dateifehler. Bei einem Teil nur die Fehlerart: Pfad
    // und Fehlertext würden ihn nennen.
    fn report(&self, error: &std::io::Error, path: &Path, event: &'static str) {
        if self.part.is_some() {
            tracing::warn!(kind = ?error.kind(), "{event}");
        } else {
            tracing::warn!(%error, path = %path.display(), "{event}");
        }
    }

    /// Öffnet den Store für das aktuelle harw-Home.
    ///
    /// # Beschreibung
    /// Ermittelt das Home über [`harw_home::paths::home_dir`]. Schlägt das fehl,
    /// wird der Fehler protokolliert und ein pfadloser Store zurückgegeben; die
    /// TUI läuft dann ohne persistente Historie weiter.
    ///
    /// # Argumente
    /// - `cap` (`usize`): Obergrenze der beim Laden zurückgegebenen Einträge.
    ///
    /// # Rückgabe
    /// Einen [`InputHistoryStore`], gegebenenfalls ohne Pfad.
    ///
    /// # Nebenläufigkeit
    /// Liest nur Umgebungsvariablen und ist von jedem Thread aus aufrufbar.
    pub(crate) fn open(cap: usize) -> Self {
        match harw_home::paths::home_dir() {
            Ok(home) => Self {
                path: Some(harw_home::paths::input_history_path(&home)),
                cap,
                part: None,
            },
            Err(error) => {
                tracing::warn!(%error, "tui.input_history.home_unavailable");
                Self::transient(cap)
            }
        }
    }

    /// Lädt die jüngsten Einträge, älteste zuerst.
    ///
    /// # Beschreibung
    /// Liest die Datei vollständig, entfernt leere Zeilen, macht das Escaping
    /// rückgängig und schneidet auf die letzten `cap` Einträge zu. Ungültiges
    /// UTF-8 wird ersetzt, damit eine beschädigte Zeile nicht die übrigen
    /// verdeckt. Eine fehlende Datei ist der Normalfall beim ersten Start und
    /// liefert eine leere Liste.
    ///
    /// Enthält die Datei mehr als `cap` Einträge, wird sie dabei gekürzt. Ein
    /// Fehler dabei wird nur protokolliert.
    ///
    /// # Rückgabe
    /// Die Einträge in chronologischer Reihenfolge.
    pub(crate) fn load(&self) -> Vec<String> {
        let Some(path) = self.usable_path() else {
            return Vec::new();
        };
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                self.report(&error, path, "tui.input_history.read_failed");
                return Vec::new();
            }
        };
        let lines = entry_lines(&raw);
        let surplus = lines.len().saturating_sub(self.cap);
        if surplus > 0
            && let Err(error) = self.compact(path)
        {
            self.report(&error, path, "tui.input_history.compact_failed");
        }
        lines
            .into_iter()
            .skip(surplus)
            .map(|line| {
                let line = String::from_utf8_lossy(line);
                decode(line.strip_suffix('\r').unwrap_or(&line))
            })
            .collect()
    }

    // Kürzt die Datei atomar auf die jüngsten `cap` Einträge. Was dabei nicht
    // sicher möglich ist (Datei gesperrt, ersetzt oder fremd), bleibt
    // unverändert für den nächsten Start.
    fn compact(&self, path: &Path) -> std::io::Result<()> {
        if self.cap == 0 {
            return Ok(());
        }
        // `write_atomic` ersetzt einen Symlink statt seines Ziels.
        let target = std::fs::canonicalize(path)?;
        let mut file = OpenOptions::new().read(true).append(true).open(&target)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        let metadata = file.metadata()?;
        // Unter sudo ginge die Datei durch das Ersetzen an root über.
        if !metadata.is_file()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || !is_current(&file, &target)?
        {
            return Ok(());
        }
        // Erst der Stand unter der Sperre zählt: Eine andere Instanz kann seit
        // dem Laden angehängt haben.
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        let lines = entry_lines(&raw);
        let surplus = lines.len().saturating_sub(self.cap);
        if surplus == 0 {
            return Ok(());
        }
        let mut kept = Vec::with_capacity(raw.len());
        for line in lines.into_iter().skip(surplus) {
            kept.extend_from_slice(line);
            kept.push(b'\n');
        }
        let mode = metadata.permissions().mode() & 0o777;
        // Die Sperre endet mit `file`, also erst nach dem Umbenennen.
        write_atomic(&target, &kept, AtomicWriteOptions::with_mode(mode))
    }

    /// Hängt einen Eintrag an die Datei an.
    ///
    /// # Beschreibung
    /// Schreibt den escapten Eintrag als eine Zeile im Anhänge-Modus. Leere
    /// oder rein aus Leerraum bestehende Eingaben werden übersprungen. Ein
    /// Schreibfehler wird protokolliert und sonst ignoriert: die laufende
    /// Sitzung behält ihre Historie im Speicher. Das Verzeichnis eines
    /// abgeschirmten Teils wird nie angelegt, denn ein gelöschter Teil darf so
    /// nicht zurückkommen.
    ///
    /// # Argumente
    /// - `entry` (`&str`): die abgesendete Eingabe im Originaltext.
    ///
    /// # Nebenläufigkeit
    /// Eine Zeile wird im Anhänge-Modus in einem Rutsch geschrieben, parallele
    /// Schreiber stören sich also nicht. Die Sperre hält den Eintrag aus einer
    /// Datei heraus, die [`Self::load`] gerade ersetzt.
    pub(crate) fn append(&self, entry: &str) {
        if entry.trim().is_empty() {
            return;
        }
        let Some(path) = self.usable_path() else {
            return;
        };
        if self.part.is_none()
            && let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            self.report(&error, parent, "tui.input_history.mkdir_failed");
            return;
        }
        match open_for_append(path) {
            Ok(mut file) => {
                let record = format!("{}\n", encode(entry));
                if let Err(error) = file.write_all(record.as_bytes()) {
                    self.report(&error, path, "tui.input_history.write_failed");
                }
            }
            Err(error) => {
                self.report(&error, path, "tui.input_history.open_failed");
            }
        }
    }
}

// Die nicht leeren Zeilen der Datei, unverändert und ohne Zeilenende.
fn entry_lines(raw: &[u8]) -> Vec<&[u8]> {
    raw.split(|byte| *byte == b'\n')
        .filter(|line| !String::from_utf8_lossy(line).trim().is_empty())
        .collect()
}

// Öffnet die Datei zum Anhängen und sperrt sie. Ohne Sperre kann hier auch
// niemand kürzen; dann wird wie ohne Sperre geschrieben.
fn open_for_append(path: &Path) -> std::io::Result<File> {
    for _ in 0..MAX_OPEN_ATTEMPTS {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let locked = loop {
            match file.lock() {
                Ok(()) => break true,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => {
                    tracing::debug!(%error, "tui.input_history.lock_unavailable");
                    break false;
                }
            }
        };
        // Lässt sich der Pfad nicht prüfen, ist Schreiben besser als Verwerfen.
        if !locked || is_current(&file, path).unwrap_or(true) {
            return Ok(file);
        }
    }
    Err(std::io::Error::other("input history keeps being replaced"))
}

// Ob `path` noch die geöffnete Datei bezeichnet.
fn is_current(file: &File, path: &Path) -> std::io::Result<bool> {
    let open = file.metadata()?;
    match std::fs::metadata(path) {
        Ok(named) => Ok(open.dev() == named.dev() && open.ino() == named.ino()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

// Ersetzt Backslash und Zeilenumbruch durch ihre Escape-Sequenzen, damit ein
// Eintrag garantiert eine Zeile belegt.
fn encode(entry: &str) -> String {
    let mut out = String::with_capacity(entry.len());
    for ch in entry.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

// Kehrt [`encode`] um. Eine unbekannte Escape-Sequenz bleibt unverändert
// stehen, statt Zeichen zu verschlucken.
fn decode(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use harw_home::project_registry::{
        CreateIsolated, PendingOperation, SessionInventory, activate_create, begin_create,
        begin_delete, prepare_create,
    };
    use harw_home::{ProjectRecord, UiaPrincipal};

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    #[test]
    fn history_survives_reopening_with_multiline_and_literal_escapes() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("history directory"))?;
        let path = directory.path().join("input_history");
        let store = InputHistoryStore {
            path: Some(path.clone()),
            cap: 2,
            part: None,
        };
        store.append("old");
        store.append("first\nsecond \\n");
        store.append("carriage\rreturn");
        store.append("   ");
        let reopened = InputHistoryStore {
            path: Some(path),
            cap: 2,
            part: None,
        };
        assert_eq!(reopened.load(), ["first\nsecond \\n", "carriage\rreturn"]);
        Ok(())
    }

    fn store(path: &Path, cap: usize) -> InputHistoryStore {
        InputHistoryStore {
            path: Some(path.to_path_buf()),
            cap,
            part: None,
        }
    }

    #[test]
    fn overfull_history_is_shortened_to_the_newest_entries() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("history directory"))?;
        let path = directory.path().join("input_history");
        let store = store(&path, 2);
        for entry in ["one", "two", "three", "four\nlines", "five"] {
            store.append(entry);
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))
            .map_err(ctx("set mode"))?;

        assert_eq!(store.load(), ["four\nlines", "five"]);
        let raw = std::fs::read_to_string(&path).map_err(ctx("read history"))?;
        assert_eq!(raw, "four\\nlines\nfive\n");
        let mode = std::fs::metadata(&path).map_err(ctx("metadata"))?.mode();
        assert_eq!(mode & 0o777, 0o640);

        store.append("six");
        assert_eq!(store.load(), ["five", "six"]);
        Ok(())
    }

    #[test]
    fn history_within_the_cap_is_not_rewritten() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("history directory"))?;
        let path = directory.path().join("input_history");
        let store = store(&path, 2);
        store.append("one");
        store.append("two");
        let before = std::fs::metadata(&path).map_err(ctx("metadata"))?.ino();
        assert_eq!(store.load(), ["one", "two"]);
        let after = std::fs::metadata(&path).map_err(ctx("metadata"))?.ino();
        assert_eq!(before, after);
        Ok(())
    }

    #[test]
    fn zero_cap_never_empties_the_file() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("history directory"))?;
        let path = directory.path().join("input_history");
        let store = store(&path, 0);
        store.append("one");
        assert!(store.load().is_empty());
        let raw = std::fs::read_to_string(&path).map_err(ctx("read history"))?;
        assert_eq!(raw, "one\n");
        Ok(())
    }

    #[test]
    fn symlinked_history_keeps_the_link_and_shortens_the_target() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("history directory"))?;
        let target = directory.path().join("elsewhere");
        let link = directory.path().join("input_history");
        std::fs::write(&target, "one\ntwo\nthree\n").map_err(ctx("write target"))?;
        std::os::unix::fs::symlink(&target, &link).map_err(ctx("symlink"))?;

        assert_eq!(store(&link, 1).load(), ["three"]);
        let kind = std::fs::symlink_metadata(&link).map_err(ctx("link metadata"))?;
        assert!(kind.file_type().is_symlink());
        let raw = std::fs::read_to_string(&target).map_err(ctx("read target"))?;
        assert_eq!(raw, "three\n");
        Ok(())
    }

    #[test]
    fn entries_appended_during_shortening_are_kept() -> TestResult {
        const WRITERS: usize = 3;
        const PER_WRITER: usize = 10;
        let directory = tempfile::tempdir().map_err(ctx("history directory"))?;
        let path = directory.path().join("input_history");
        let old: String = (0..200).map(|index| format!("old {index}\n")).collect();
        std::fs::write(&path, old).map_err(ctx("write history"))?;
        let history = store(&path, 100);

        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..WRITERS)
                .map(|writer| {
                    let history = history.clone();
                    scope.spawn(move || {
                        for index in 0..PER_WRITER {
                            history.append(&format!("new {writer} {index}"));
                        }
                    })
                })
                .collect();
            while !writers.iter().all(|writer| writer.is_finished()) {
                history.load();
            }
        });

        let entries = history.load();
        assert_eq!(entries.len(), 100);
        for writer in 0..WRITERS {
            for index in 0..PER_WRITER {
                let wanted = format!("new {writer} {index}");
                assert!(entries.contains(&wanted), "{wanted} is lost");
            }
        }
        Ok(())
    }

    #[test]
    fn invalid_utf8_in_one_line_does_not_hide_the_others() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("history directory"))?;
        let path = directory.path().join("input_history");
        std::fs::write(&path, b"one\nbro\xffken\ntwo\n").map_err(ctx("write history"))?;
        assert_eq!(store(&path, 10).load(), ["one", "bro\u{fffd}ken", "two"]);
        Ok(())
    }

    // Ein Home und ein Projektordner, beide unterhalb des Temp-Verzeichnisses.
    fn world(base: &Path) -> TestResult<(PathBuf, PathBuf)> {
        let base = std::fs::canonicalize(base).map_err(ctx("test directory"))?;
        let (home, folder) = (base.join("home"), base.join("work").join("garden"));
        std::fs::create_dir_all(home.join("profiles/default")).map_err(ctx("home"))?;
        std::fs::create_dir_all(&folder).map_err(ctx("project folder"))?;
        Ok((home, folder))
    }

    fn context(home: &Path, folder: &Path) -> TestResult<ResolvedHomeContext> {
        let project = harw_home::discover_project(folder, &[]).map_err(ctx("discover"))?;
        ResolvedHomeContext::new(home, "default".to_owned(), project).map_err(ctx("home context"))
    }

    fn isolate(home: &Path, folder: &Path) -> TestResult<ProjectRecord> {
        let request = CreateIsolated {
            folder: folder.to_path_buf(),
            name: "Garden".to_owned(),
            request_id: "request-1".to_owned(),
            principal: UiaPrincipal::profile_root("default").map_err(ctx("principal"))?,
            read_general: false,
            include_unknown_origin: false,
            read_projects: false,
            released: false,
            part_base: home.join("profiles/default"),
        };
        let record = begin_create(home, &request, &SessionInventory::complete(Vec::new()))
            .map_err(ctx("begin create"))?;
        let Some(PendingOperation::Create { operation, .. }) = &record.pending else {
            return Err(TestError::Missing("open creation"));
        };
        prepare_create(home, &record.id, operation).map_err(ctx("prepare create"))?;
        activate_create(home, &record.id, operation).map_err(ctx("activate create"))
    }

    #[test]
    fn an_ordinary_project_uses_the_history_of_the_home() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("test directory"))?;
        let (home, folder) = world(directory.path())?;
        let ordinary = InputHistoryStore::for_context(Some(&context(&home, &folder)?), 10);
        ordinary.append("shared");
        assert_eq!(InputHistoryStore::at_home(&home, 10).load(), ["shared"]);

        // Ohne Kontext gibt es keinen Rückfall auf die Datei des Homes.
        let unknown = InputHistoryStore::for_context(None, 10);
        unknown.append("lost");
        assert!(unknown.load().is_empty());
        assert_eq!(ordinary.load(), ["shared"]);
        Ok(())
    }

    #[test]
    fn an_isolated_project_keeps_its_history_in_its_part() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("test directory"))?;
        let (home, folder) = world(directory.path())?;
        let shared = InputHistoryStore::at_home(&home, 10);
        shared.append("shared");
        isolate(&home, &folder)?;
        let context = context(&home, &folder)?;
        let part = InputHistoryStore::for_context(Some(&context), 1);
        assert!(part.load().is_empty());
        part.append("first secret");
        part.append("secret");
        assert_eq!(part.load(), ["secret"]);
        assert_eq!(shared.load(), ["shared"]);
        let layout = context.memory.part_layout();
        let layout = layout.ok_or(TestError::Missing("part"))?;
        let raw = std::fs::read_to_string(&layout.input_history).map_err(ctx("part history"))?;
        assert_eq!(raw, "secret\n");
        let shown = format!("{part:?}");
        assert!(!shown.contains("project-parts"), "{shown}");
        Ok(())
    }

    #[test]
    fn a_deleted_part_is_neither_read_nor_created_again() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("test directory"))?;
        let (home, folder) = world(directory.path())?;
        let record = isolate(&home, &folder)?;
        let context = context(&home, &folder)?;
        let part = InputHistoryStore::for_context(Some(&context), 10);
        part.append("secret");
        let layout = context.memory.part_layout();
        let root = layout.ok_or(TestError::Missing("part"))?.root;

        // Nur das Verzeichnis fehlt: Es entsteht nicht durch eine Eingabe neu.
        let aside = root.with_extension("aside");
        std::fs::rename(&root, &aside).map_err(ctx("move part"))?;
        part.append("again");
        assert!(part.load().is_empty() && !root.exists());
        std::fs::rename(&aside, &root).map_err(ctx("restore part"))?;

        begin_delete(
            &home,
            &record.id,
            &UiaPrincipal::profile_root("default").map_err(ctx("principal"))?,
            record.revision,
            &record.name,
            false,
        )
        .map_err(ctx("begin delete"))?;
        part.append("late");
        assert!(part.load().is_empty());
        let raw = std::fs::read_to_string(root.join("input_history")).map_err(ctx("history"))?;
        assert_eq!(raw, "secret\n");
        assert!(InputHistoryStore::at_home(&home, 10).load().is_empty());
        Ok(())
    }
}
