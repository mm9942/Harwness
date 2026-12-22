//! Tauscht die Programme einer Installation als einen Satz und wieder zurück.
//!
//! # Ablauf
//! Alle Schritte sind Umbenennungen innerhalb des Installationsverzeichnisses
//! (Hardlinks gibt es im App-Speicher von Termux nicht). [`Renames`] merkt sich
//! jede; scheitert eine, laufen alle in umgekehrter Reihenfolge zurück. Danach
//! liegen Programme, frühere `<name>.old` und der frühere Stand wieder an ihrem
//! Platz.
//!
//! # Stand
//! `.harw-update-previous.json` nennt, welche Programme zum installierten und
//! welche `<name>.old` zum vorigen Satz gehören. Er wird vor dem ersten
//! Programm weggeräumt und erst nach dem letzten neu gesetzt: ein hart
//! abgebrochener Tausch hinterlässt keinen Stand, und `--rollback` lehnt ab,
//! statt aus losen `.old`-Dateien einen Satz zu raten.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{RELEASE_BINARIES, Staging};

/// Stand des letzten Tauschs, relativ zum Installationsverzeichnis.
const RECORD_FILE: &str = ".harw-update-previous.json";

const RECORD_SCHEMA: u32 = 1;

/// Welche Dateien zum installierten und welche zum vorigen Satz gehören.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SwapRecord {
    schema: u32,
    binaries: Vec<SwapEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SwapEntry {
    name: String,
    /// `<name>` gehört zum installierten Satz.
    current: bool,
    /// `<name>.old` gehört zum vorigen Satz.
    previous: bool,
}

impl SwapRecord {
    /// Liest den Stand und gleicht ihn mit den Dateien ab. Ändert nichts.
    ///
    /// # Errors
    /// Der Stand fehlt, ist ungültig oder passt nicht zu `bindir`.
    pub(super) fn load(bindir: &Path) -> Result<Self, String> {
        let by_hand = format!(
            "Von Hand: harw-Dienste anhalten und in {} die zusammengehörigen `<name>.old` nach \
             `<name>` umbenennen.",
            bindir.display()
        );
        let path = bindir.join(RECORD_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(format!(
                    "Kein Stand zum Zurückkehren vorhanden (ältere harw-Versionen und \
                     Quell-Updates legen keinen an); nichts geändert. {by_hand}"
                ));
            }
            Err(error) => return Err(format!("{} nicht lesbar: {error}", path.display())),
        };
        serde_json::from_slice::<Self>(&bytes)
            .map_err(|error| error.to_string())
            .and_then(|record| record.check(bindir).map(|()| record))
            .map_err(|error| {
                format!(
                    "{} passt nicht zur Installation ({error}); nichts geändert. {by_hand}",
                    path.display()
                )
            })
    }

    fn check(&self, bindir: &Path) -> Result<(), String> {
        if self.schema != RECORD_SCHEMA {
            return Err(format!("unbekanntes Schema {}", self.schema));
        }
        for (index, entry) in self.binaries.iter().enumerate() {
            if !RELEASE_BINARIES.contains(&entry.name.as_str()) {
                return Err(format!("unbekanntes Programm {:?}", entry.name));
            }
            if self.binaries[..index]
                .iter()
                .any(|earlier| earlier.name == entry.name)
            {
                return Err(format!("`{}` ist doppelt genannt", entry.name));
            }
            if present(&bindir.join(&entry.name))? != entry.current
                || present(&old_path(bindir, &entry.name))? != entry.previous
            {
                return Err(format!(
                    "`{0}` oder `{0}.old` wurde seitdem geändert",
                    entry.name
                ));
            }
        }
        if !self
            .binaries
            .iter()
            .any(|entry| entry.name == "harw" && entry.current && entry.previous)
        {
            return Err("`harw` hat keine vorige Fassung".to_owned());
        }
        Ok(())
    }

    /// Tauscht jedes `<name>` mit `<name>.old`. Der Stand danach beschreibt den
    /// umgekehrten Tausch, ein zweiter Aufruf kehrt also wieder um.
    pub(super) fn restore(&self, bindir: &Path, staging: Staging) -> Result<(), String> {
        let next = Self {
            schema: RECORD_SCHEMA,
            binaries: self
                .binaries
                .iter()
                .map(|entry| SwapEntry {
                    name: entry.name.clone(),
                    current: entry.previous,
                    previous: entry.current,
                })
                .collect(),
        };
        swap(bindir, staging, &next, |renames, aside| {
            // Die CLI zuletzt, nach den Programmen, die sie startet.
            let (harw, helpers): (Vec<_>, Vec<_>) =
                self.binaries.iter().partition(|entry| entry.name == "harw");
            for entry in helpers.into_iter().chain(harw) {
                let installed = bindir.join(&entry.name);
                let old = old_path(bindir, &entry.name);
                let parked = aside.join(&entry.name);
                if entry.current {
                    renames.rename(&installed, &parked)?;
                }
                if entry.previous {
                    renames.rename(&old, &installed)?;
                }
                if entry.current {
                    renames.rename(&parked, &old)?;
                }
            }
            Ok(())
        })
    }
}

/// Setzt den entpackten Satz ein und behält den bisherigen als `<name>.old`.
///
/// # Errors
/// Nach einem Fehler ist der Satz von vorher wiederhergestellt. Gelingt auch
/// das nicht vollständig, nennt die Meldung die betroffenen Dateien und das
/// Verzeichnis, in dem ihre Kopien liegen.
pub(super) fn replace_set(
    bindir: &Path,
    staging: Staging,
    staged: &[(&'static str, PathBuf)],
) -> Result<(), String> {
    let mut binaries = Vec::with_capacity(staged.len());
    for (name, _) in staged {
        binaries.push(SwapEntry {
            name: (*name).to_owned(),
            current: true,
            previous: present(&bindir.join(name))?,
        });
    }
    let next = SwapRecord {
        schema: RECORD_SCHEMA,
        binaries,
    };
    swap(bindir, staging, &next, |renames, aside| {
        for ((name, file), entry) in staged.iter().zip(&next.binaries) {
            let installed = bindir.join(name);
            let old = old_path(bindir, name);
            if present(&old)? {
                renames.rename(&old, &old_path(aside, name))?;
            }
            if entry.previous {
                renames.rename(&installed, &old)?;
            }
            renames.rename(file, &installed)?;
        }
        Ok(())
    })
}

/// Entfernt den Stand; danach lehnt `--rollback` ab.
pub(super) fn discard_record(bindir: &Path) -> Result<(), String> {
    let path = bindir.join(RECORD_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{} nicht entfernbar: {error}", path.display())),
    }
}

/// Ob `--rollback` einen Stand vorfindet.
pub(super) fn has_record(bindir: &Path) -> bool {
    present(&bindir.join(RECORD_FILE)).unwrap_or(false)
}

/// Führt `steps` zwischen dem Wegräumen des alten und dem Setzen des neuen
/// Stands aus und nimmt nach einem Fehler alles zurück. `steps` bekommt ein
/// leeres Verzeichnis für beiseitegelegte Dateien.
fn swap(
    bindir: &Path,
    staging: Staging,
    next: &SwapRecord,
    steps: impl FnOnce(&mut Renames, &Path) -> Result<(), String>,
) -> Result<(), String> {
    let aside = staging.path().join("previous");
    std::fs::create_dir(&aside)
        .map_err(|error| format!("{} nicht anlegbar: {error}", aside.display()))?;
    let next_file = staging.path().join("next-record.json");
    let json = serde_json::to_vec(next).map_err(|error| error.to_string())?;
    std::fs::write(&next_file, json)
        .map_err(|error| format!("{} nicht schreibbar: {error}", next_file.display()))?;

    let record = bindir.join(RECORD_FILE);
    let mut renames = Renames::default();
    let outcome = move_record_aside(&mut renames, &record, &aside)
        .and_then(|()| steps(&mut renames, &aside))
        .and_then(|()| renames.rename(&next_file, &record));
    let Err(error) = outcome else {
        return Ok(());
    };
    let stuck = renames.undo();
    if stuck.is_empty() {
        return Err(format!("{error}; die vorige Installation ist unverändert"));
    }
    let kept = staging.keep();
    Err(format!(
        "{error}; diese Dateien liegen noch nicht wieder an ihrem Platz: {}. Beiseitegelegte \
         Kopien bleiben in {}.",
        stuck.join(", "),
        kept.display()
    ))
}

fn move_record_aside(renames: &mut Renames, record: &Path, aside: &Path) -> Result<(), String> {
    if present(record)? {
        renames.rename(record, &aside.join(RECORD_FILE))?;
    }
    Ok(())
}

/// Die ausgeführten Umbenennungen in ihrer Reihenfolge.
#[derive(Default)]
struct Renames(Vec<(PathBuf, PathBuf)>);

impl Renames {
    /// Benennt um, ohne je eine vorhandene Datei zu überschreiben.
    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), String> {
        rename_new(from, to)?;
        self.0.push((from.to_path_buf(), to.to_path_buf()));
        Ok(())
    }

    /// Nimmt alles zurück und nennt, was nicht zurückging (`<ist> → <soll>`).
    fn undo(self) -> Vec<String> {
        self.0
            .into_iter()
            .rev()
            .filter(|(from, to)| rename_new(to, from).is_err())
            .map(|(from, to)| format!("{} → {}", to.display(), from.display()))
            .collect()
    }
}

fn rename_new(from: &Path, to: &Path) -> Result<(), String> {
    if present(to)? {
        return Err(format!("{} ist bereits vorhanden", to.display()));
    }
    std::fs::rename(from, to).map_err(|error| {
        format!(
            "{} nicht nach {} umbenennbar: {error}",
            from.display(),
            to.display()
        )
    })
}

/// Ob unter `path` ein Eintrag liegt, ohne Links zu folgen. Nur `NotFound`
/// heißt abwesend.
fn present(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("{} nicht prüfbar: {error}", path.display())),
    }
}

fn old_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.old"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Name und Inhalt jeder Datei in `dir`.
    fn files(dir: &Path) -> Result<BTreeMap<String, String>, Box<dyn std::error::Error>> {
        let mut found = BTreeMap::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            found.insert(
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read_to_string(entry.path())?,
            );
        }
        Ok(found)
    }

    /// Setzt `names` mit `content` ein, wie nach dem Entpacken.
    fn update(bindir: &Path, names: &[&'static str], content: &str) -> Result<(), String> {
        let staging = Staging::create(bindir)?;
        let mut staged = Vec::new();
        for name in names {
            let file = staging.path().join(name);
            std::fs::write(&file, content).map_err(|error| error.to_string())?;
            staged.push((*name, file));
        }
        replace_set(bindir, staging, &staged)
    }

    fn content(bindir: &Path, name: &str) -> Option<String> {
        std::fs::read_to_string(bindir.join(name)).ok()
    }

    #[test]
    fn replace_keeps_exactly_the_previous_set() -> TestResult {
        let dir = tempfile::tempdir()?;
        let bindir = dir.path();
        update(bindir, &["killer", "harw"], "1")?;
        assert_eq!(content(bindir, "harw.old"), None);
        update(bindir, &["killer", "harw"], "2")?;
        update(bindir, &["killer", "harw"], "3")?;
        for name in ["killer", "harw"] {
            assert_eq!(content(bindir, name).as_deref(), Some("3"));
            let old = content(bindir, &format!("{name}.old"));
            assert_eq!(old.as_deref(), Some("2"));
        }
        // Zwei Programme, zwei `.old`, der Stand; kein Staging-Rest.
        assert_eq!(files(bindir)?.len(), 5);
        Ok(())
    }

    #[test]
    fn failure_in_the_middle_restores_binaries_backups_and_record() -> TestResult {
        let dir = tempfile::tempdir()?;
        let bindir = dir.path();
        update(bindir, &["killer", "harw"], "1")?;
        update(bindir, &["killer", "harw"], "2")?;
        let before = files(bindir)?;

        let staging = Staging::create(bindir)?;
        let killer = staging.path().join("killer");
        std::fs::write(&killer, "3")?;
        // `harw` fehlt im Staging: erst der zweite Schritt scheitert.
        let staged = [("killer", killer), ("harw", staging.path().join("harw"))];
        assert!(replace_set(bindir, staging, &staged).is_err());
        assert_eq!(files(bindir)?, before);
        SwapRecord::load(bindir)?;
        Ok(())
    }

    #[test]
    fn undo_never_overwrites_and_names_what_is_stuck() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&from, "moved")?;
        let mut renames = Renames::default();
        renames.rename(&from, &to)?;
        std::fs::write(&from, "foreign")?;
        let stuck = renames.undo();
        assert_eq!(stuck.len(), 1);
        assert_eq!(std::fs::read_to_string(&from)?, "foreign");
        assert_eq!(std::fs::read_to_string(&to)?, "moved");
        Ok(())
    }

    #[test]
    fn rollback_returns_the_set_and_a_second_one_undoes_it() -> TestResult {
        let dir = tempfile::tempdir()?;
        let bindir = dir.path();
        update(bindir, &["killer", "harw"], "1")?;
        // Ein Hilfsprogramm kommt mit der neuen Version erst hinzu.
        update(bindir, &["killer", "harw-cloud-files", "harw"], "2")?;
        let updated = files(bindir)?;

        SwapRecord::load(bindir)?.restore(bindir, Staging::create(bindir)?)?;
        assert_eq!(content(bindir, "harw").as_deref(), Some("1"));
        assert_eq!(content(bindir, "killer").as_deref(), Some("1"));
        assert_eq!(content(bindir, "harw.old").as_deref(), Some("2"));
        assert_eq!(content(bindir, "harw-cloud-files"), None);
        assert_eq!(
            content(bindir, "harw-cloud-files.old").as_deref(),
            Some("2")
        );

        SwapRecord::load(bindir)?.restore(bindir, Staging::create(bindir)?)?;
        assert_eq!(files(bindir)?, updated);
        Ok(())
    }

    #[test]
    fn rollback_refuses_a_missing_or_inconsistent_record() -> TestResult {
        let dir = tempfile::tempdir()?;
        let bindir = dir.path();
        // Lose `.old`-Dateien allein sind kein Satz.
        std::fs::write(bindir.join("harw"), "2")?;
        std::fs::write(bindir.join("harw.old"), "1")?;
        assert!(SwapRecord::load(bindir).is_err());

        let entry = |name: &str, current: bool, previous: bool| {
            serde_json::json!({"name": name, "current": current, "previous": previous})
        };
        let harw = entry("harw", true, true);
        let write = |schema: u32, binaries: Vec<serde_json::Value>| {
            let record = serde_json::json!({"schema": schema, "binaries": binaries});
            std::fs::write(bindir.join(RECORD_FILE), record.to_string())
        };
        write(1, vec![harw.clone()])?;
        SwapRecord::load(bindir)?;

        for (schema, binaries) in [
            (2, vec![harw.clone()]),
            (1, vec![]),
            (1, vec![entry("harw", true, false)]),
            (1, vec![harw.clone(), harw.clone()]),
            (1, vec![entry("../harw", true, true), harw.clone()]),
            (1, vec![entry("killer", true, true), harw.clone()]),
        ] {
            write(schema, binaries.clone())?;
            assert!(SwapRecord::load(bindir).is_err(), "{schema} {binaries:?}");
        }
        std::fs::write(
            bindir.join(RECORD_FILE),
            r#"{"schema":1,"binaries":[],"extra":1}"#,
        )?;
        assert!(SwapRecord::load(bindir).is_err());
        assert_eq!(content(bindir, "harw").as_deref(), Some("2"));

        discard_record(bindir)?;
        discard_record(bindir)?;
        assert!(!has_record(bindir));
        Ok(())
    }
}
