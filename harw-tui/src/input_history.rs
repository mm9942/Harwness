//! Persistente Eingabe-Historie der TUI.
//!
//! # Verantwortlichkeit
//! Dieses Modul besitzt genau eine Aufgabe: die abgesendeten Eingaben über
//! Sitzungsgrenzen hinweg aufzubewahren, damit sie beim nächsten Start wieder
//! mit den Pfeiltasten erreichbar sind. Es kennt weder den [`crate::input_editor::InputEditor`]
//! noch dessen Navigationszustand — es lädt und hängt an, sonst nichts.
//!
//! # Schlüsseltypen
//! - [`InputHistoryStore`] — Dateizugriff auf `<harw-home>/input_history`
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
#[derive(Debug, Clone)]
pub(crate) struct InputHistoryStore {
    path: Option<PathBuf>,
    cap: usize,
}

impl InputHistoryStore {
    /// Keep a composer's submitted lines in its editor only.
    pub(crate) fn transient(cap: usize) -> Self {
        Self { path: None, cap }
    }

    /// Open history in the home selected by the runtime (including `--home`).
    pub(crate) fn at_home(home: &std::path::Path, cap: usize) -> Self {
        Self {
            path: Some(harw_home::paths::input_history_path(home)),
            cap,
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
            },
            Err(error) => {
                tracing::warn!(%error, "tui.input_history.home_unavailable");
                Self { path: None, cap }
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
        let Some(path) = self.path.as_ref() else {
            return Vec::new();
        };
        let raw = match std::fs::read(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "tui.input_history.read_failed");
                return Vec::new();
            }
        };
        let lines = entry_lines(&raw);
        let surplus = lines.len().saturating_sub(self.cap);
        if surplus > 0
            && let Err(error) = self.compact(path)
        {
            tracing::warn!(%error, "tui.input_history.compact_failed");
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
    /// Sitzung behält ihre Historie im Speicher.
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
        let Some(path) = self.path.as_ref() else {
            return;
        };
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            tracing::warn!(%error, path = %parent.display(), "tui.input_history.mkdir_failed");
            return;
        }
        match open_for_append(path) {
            Ok(mut file) => {
                let record = format!("{}\n", encode(entry));
                if let Err(error) = file.write_all(record.as_bytes()) {
                    tracing::warn!(%error, path = %path.display(), "tui.input_history.write_failed");
                }
            }
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "tui.input_history.open_failed");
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
    use super::*;
    use crate::test_support::{TestResult, ctx};

    #[test]
    fn history_survives_reopening_with_multiline_and_literal_escapes() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("history directory"))?;
        let path = directory.path().join("input_history");
        let store = InputHistoryStore {
            path: Some(path.clone()),
            cap: 2,
        };
        store.append("old");
        store.append("first\nsecond \\n");
        store.append("carriage\rreturn");
        store.append("   ");
        let reopened = InputHistoryStore {
            path: Some(path),
            cap: 2,
        };
        assert_eq!(reopened.load(), ["first\nsecond \\n", "carriage\rreturn"]);
        Ok(())
    }

    fn store(path: &Path, cap: usize) -> InputHistoryStore {
        InputHistoryStore {
            path: Some(path.to_path_buf()),
            cap,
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
}
