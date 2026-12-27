//! Aktualisierung der mitgelieferten Bundle-Dateien über ein Manifest
//! (Runde 7, Teil T6).
//!
//! # Verantwortung
//! Früher schrieb [`crate::scaffold::ensure_home`] jede Bundle-Datei nur,
//! wenn sie fehlte — eine neue Fassung eines Skills oder Agenten erreichte
//! bestehende Installationen nie. Dieses Modul führt deshalb
//! `<home>/.bundle-manifest.toml`: je Bundle-Pfad der SHA-256 des zuletzt
//! **installierten** Inhalts. Daraus folgt je Datei:
//!
//! | Lage | Wirkung |
//! |---|---|
//! | Datei fehlt | neu schreiben |
//! | Datei entspricht schon dem Bundle | nichts tun |
//! | Datei == installierter Hash, Bundle neu | überschreiben (Update) |
//! | Datei von der Nutzerin geändert, Bundle neu | nicht anfassen; neue Fassung als `<datei>.harw-neu` daneben, Hinweis im Bericht |
//! | Datei geändert, Bundle unverändert | nichts tun |
//! | kein Manifest-Eintrag (Alt-Installation) und Datei weicht ab | wie „geändert“: `<datei>.harw-neu` |
//!
//! Eine vorhandene Datei, die exakt dem aktuellen Bundle entspricht, wird
//! (auch bei Alt-Installationen ohne Manifest) ins Manifest aufgenommen.
//!
//! # Fehlerverhalten
//! Ein fehlendes **oder** unlesbares Manifest gilt als „kein Manifest“: das
//! ist die vorsichtigste Deutung, denn dann wird keine abweichende Datei
//! überschrieben, sondern höchstens eine `.harw-neu` daneben gelegt. I/O-Fehler
//! an Bundle-Dateien brechen mit [`HomeError::Io`] ab.
//!
//! In einen für alle beschreibbaren Ordner ohne Sticky-Bit wird nie
//! geschrieben. Der Fehler nennt dann genau diesen Ordner und die Abhilfe
//! ([`shared_writable_remedy`]); [`shared_writable_folders`] listet alle
//! solchen Ordner im Home. Rechte ändert dieses Modul nie selbst.
//!
//! # Nebenläufigkeit
//! Kein Locking; ein `harw`-Prozess pro Root-Space ist die erwartete Nutzung
//! (wie beim übrigen Scaffolding).

use std::collections::BTreeMap;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harw_fsutil::atomic::is_shared_writable_refusal;
use harw_fsutil::{
    AtomicWriteOptions, EntryType, OpenMode, WalkLimits, ensure_not_shared_writable, open_beneath,
    open_dir_nofollow, walk_beneath_fd, write_atomic,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::bundle::BundledFile;
use crate::error::{HomeError, HomeResult};

/// Dateiname des Manifests direkt unter dem Root-Space.
pub const BUNDLE_MANIFEST_FILE: &str = ".bundle-manifest.toml";

/// Endung, unter der eine neue Bundle-Fassung neben einer von der Nutzerin
/// geänderten Datei abgelegt wird.
pub const BUNDLE_NEW_SUFFIX: &str = ".harw-neu";

/// Größte Tiefe, bis zu der [`shared_writable_folders`] absteigt.
const SHARED_WALK_MAX_DEPTH: usize = 32;

/// Höchstzahl der Einträge, die [`shared_writable_folders`] ansieht.
const SHARED_WALK_MAX_ENTRIES: usize = 250_000;

/// Höchstdauer von [`shared_writable_folders`].
const SHARED_WALK_TIMEOUT: Duration = Duration::from_secs(10);

/// Kopfkommentar des Manifests.
const MANIFEST_HEADER: &str = "\
# Harwness — installierte Bundle-Dateien (automatisch gepflegt, nicht bearbeiten).
# Je Pfad der SHA-256 des zuletzt installierten Inhalts. Weicht eine Datei davon
# ab, gilt sie als von dir geändert und wird bei Updates nie überschrieben; die
# neue Fassung landet dann als <datei>.harw-neu daneben.
";

/// Serialisierte Form von `.bundle-manifest.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BundleManifest {
    /// Formatversion; derzeit immer `1`.
    #[serde(default = "manifest_version")]
    version: u32,
    /// Bundle-Pfad (mit `/`) → SHA-256 (hex) des installierten Inhalts.
    #[serde(default)]
    files: BTreeMap<String, String>,
}

/// Vorgabe für [`BundleManifest::version`].
const fn manifest_version() -> u32 {
    1
}

/// Ergebnis eines Bundle-Abgleichs.
///
/// # Beschreibung
/// Wird von [`crate::scaffold`] in den [`crate::scaffold::Scaffolded`]-Bericht
/// übernommen.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct BundleSync {
    /// Neu angelegte Dateien (vorher nicht vorhanden).
    pub(crate) written: Vec<PathBuf>,
    /// Unveränderte Dateien, die auf die neue Bundle-Fassung gehoben wurden.
    pub(crate) updated: Vec<PathBuf>,
    /// Neu geschriebene oder aufgefrischte `<datei>.harw-neu` neben von der
    /// Nutzerin geänderten Dateien.
    pub(crate) conflicts: Vec<PathBuf>,
}

/// Gleicht die Bundle-Dateien `files` unter `home` mit dem Manifest ab.
///
/// # Beschreibung
/// Setzt die Regeln aus der Modul-Doku um und schreibt danach das Manifest
/// neu, falls sich etwas geändert hat.
///
/// # Argumente
/// - `home` (`&Path`): der Root-Space.
/// - `files` (`&[BundledFile]`): die Bundle-Dateien, üblicherweise
///   [`crate::bundle::bundled_files`].
///
/// # Rückgabe
/// Ein [`BundleSync`] mit neu geschriebenen, aktualisierten und
/// danebengelegten Dateien.
///
/// # Errors
/// [`HomeError::Io`], wenn eine Bundle-Datei, ihre `.harw-neu` oder das
/// Manifest nicht gelesen bzw. geschrieben werden kann.
pub(crate) fn sync_bundle(home: &Path, files: &[BundledFile]) -> HomeResult<BundleSync> {
    let manifest_path = home.join(BUNDLE_MANIFEST_FILE);
    let previous = read_manifest(&manifest_path);
    let mut next = BundleManifest::default();
    let mut sync = BundleSync::default();

    for file in files {
        let target = file.target_in(home);
        let bundle_hash = sha256_hex(file.contents.as_bytes());
        let installed = previous
            .as_ref()
            .and_then(|manifest| manifest.files.get(file.relative_path));
        if let Some(recorded) =
            sync_file(&target, file.contents, &bundle_hash, installed, &mut sync)?
        {
            next.files.insert(file.relative_path.to_owned(), recorded);
        }
    }

    if previous.as_ref() != Some(&next) {
        write_manifest(&manifest_path, &next)?;
    }
    Ok(sync)
}

/// Gleicht eine einzelne Bundle-Datei ab.
///
/// # Rückgabe
/// Den Hash, den das Manifest für diese Datei führen soll, oder `None`, wenn
/// die Datei nicht aus dem Bundle stammt (geändert, ohne früheren Eintrag).
fn sync_file(
    target: &Path,
    contents: &str,
    bundle_hash: &str,
    installed: Option<&String>,
    sync: &mut BundleSync,
) -> HomeResult<Option<String>> {
    if !target.exists() {
        write_file(target, contents)?;
        sync.written.push(target.to_path_buf());
        return Ok(Some(bundle_hash.to_owned()));
    }
    let current = std::fs::read(target).map_err(|error| HomeError::io(target, error))?;
    let current_hash = sha256_hex(&current);
    if current_hash == bundle_hash {
        // Schon auf Stand (auch: Alt-Installation mit identischer Datei).
        return Ok(Some(bundle_hash.to_owned()));
    }
    match installed {
        // Unverändert seit der letzten Installation, Bundle neu: Update.
        Some(installed) if *installed == current_hash => {
            write_file(target, contents)?;
            sync.updated.push(target.to_path_buf());
            Ok(Some(bundle_hash.to_owned()))
        }
        // Von der Nutzerin geändert, das Bundle aber nicht: nichts zu tun.
        Some(installed) if installed == bundle_hash => Ok(Some(installed.clone())),
        // Geändert und Bundle neu, oder Alt-Installation mit abweichender
        // Datei: nie überschreiben, neue Fassung daneben legen.
        _ => {
            let sidecar = sidecar_path(target);
            if write_sidecar(&sidecar, contents)? {
                sync.conflicts.push(sidecar);
            }
            Ok(installed.cloned())
        }
    }
}

/// Schreibt `<datei>.harw-neu`, sofern sie fehlt oder einen anderen Inhalt
/// trägt. Liefert `true`, wenn geschrieben wurde.
fn write_sidecar(sidecar: &Path, contents: &str) -> HomeResult<bool> {
    if sidecar.exists() {
        let existing = std::fs::read(sidecar).map_err(|error| HomeError::io(sidecar, error))?;
        if existing == contents.as_bytes() {
            return Ok(false);
        }
    }
    write_file(sidecar, contents)?;
    Ok(true)
}

/// Pfad der neuen Fassung neben `target` (`agent.toml` → `agent.toml.harw-neu`).
fn sidecar_path(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_owned();
    name.push(BUNDLE_NEW_SUFFIX);
    PathBuf::from(name)
}

/// Schreibt `contents` atomar nach `path` und legt fehlende
/// Elternverzeichnisse an.
///
/// `write_atomic` würde einen Symlink am Ziel durch eine reguläre Datei
/// ersetzen. Diese Dateien sind aber oft Links in ein Dotfiles-Verzeichnis:
/// geschrieben wird deshalb in das aufgelöste Ziel, und der Link bleibt. Eine
/// vorhandene Datei behält ihre Rechte, eine neue bekommt `0600`.
///
/// # Errors
/// [`HomeError::Io`] bei jedem fehlgeschlagenen Zugriff. Scheitert erst der
/// abschließende Verzeichnis-`fsync`, ist der neue Inhalt schon sichtbar. Ist
/// der Zielordner für alle beschreibbar, nennt der Fehler ihn samt Abhilfe.
pub(crate) fn write_file(path: &Path, contents: &str) -> HomeResult<()> {
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = path.parent() {
        crate::scaffold::create_dir(parent)?;
    }
    let (target, options) = match std::fs::canonicalize(path) {
        Ok(target) => {
            let mode = std::fs::metadata(&target)
                .map_err(|error| HomeError::io(&target, error))?
                .permissions()
                .mode();
            (target, AtomicWriteOptions::with_mode(mode & 0o777))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Link ohne Ziel: das Ziel anlegen, den Link behalten.
            if path.is_symlink() {
                return std::fs::write(path, contents).map_err(|error| HomeError::io(path, error));
            }
            (path.to_path_buf(), AtomicWriteOptions::private())
        }
        Err(error) => return Err(HomeError::io(path, error)),
    };
    write_atomic(&target, contents.as_bytes(), options)
        .map_err(|error| write_error(path, &target, error))
}

/// Fehler von [`write_file`]: nennt bei der Ablehnung eines für alle
/// beschreibbaren Ordners diesen Ordner und die Abhilfe.
///
/// Der Ordner stammt aus dem aufgelösten `target`: bei einer verlinkten Datei
/// ist der Ordner des Linkziels abgelehnt, nicht der des Links.
fn write_error(path: &Path, target: &Path, error: std::io::Error) -> HomeError {
    if !is_shared_writable_refusal(&error) {
        return HomeError::io(path, error);
    }
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let folder = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    HomeError::io(
        path,
        std::io::Error::new(
            error.kind(),
            format!(
                "Ordner {folder:?} ist für alle beschreibbar (ohne Sticky-Bit), deshalb wird hier \
                 nichts geschrieben; Abhilfe: {}",
                shared_writable_remedy(&folder)
            ),
        ),
    )
}

/// Abhilfe für genau einen für alle beschreibbaren Ordner, immer einzeilig.
///
/// # Beschreibung
/// Ein Shell-Befehl mit gequotetem Pfad, ohne `-R`. Lässt sich der Pfad nicht
/// verlässlich als Befehl angeben (kein UTF-8 oder Steuerzeichen), steht
/// stattdessen eine Beschreibung mit maskiertem Pfad da.
///
/// # Argumente
/// - `folder` (`&Path`): der betroffene Ordner, absolut.
#[must_use]
pub fn shared_writable_remedy(folder: &Path) -> String {
    match folder.to_str() {
        Some(text) if !text.contains(char::is_control) => {
            format!("chmod o-w '{}'", text.replace('\'', r"'\''"))
        }
        _ => format!("chmod o-w auf den Ordner {folder:?}"),
    }
}

/// Ergebnis von [`shared_writable_folders`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedWritableFolders {
    /// Betroffene Ordner, absolut und sortiert.
    pub folders: Vec<PathBuf>,
    /// `false`, wenn eine Grenze erreicht wurde oder ein Ordner nicht prüfbar
    /// war; dann kann es weitere betroffene Ordner geben.
    pub complete: bool,
}

/// Listet die Ordner im Home (samt Home selbst), in die wegen `o+w` ohne
/// Sticky-Bit nichts geschrieben wird.
///
/// # Beschreibung
/// Nur lesend und nach Tiefe, Anzahl und Zeit begrenzt. `home` selbst darf ein
/// Link sein, darunter wird keinem Link gefolgt.
///
/// # Errors
/// [`HomeError::Io`], wenn das Home selbst nicht geöffnet oder gelesen werden
/// kann. Fehler darunter setzen nur [`SharedWritableFolders::complete`] auf
/// `false`.
pub fn shared_writable_folders(home: &Path) -> HomeResult<SharedWritableFolders> {
    shared_writable_folders_within(
        home,
        WalkLimits {
            max_depth: SHARED_WALK_MAX_DEPTH,
            max_entries: SHARED_WALK_MAX_ENTRIES,
            deadline: Some(Instant::now() + SHARED_WALK_TIMEOUT),
        },
    )
}

/// [`shared_writable_folders`] mit wählbaren Grenzen.
fn shared_writable_folders_within(
    home: &Path,
    limits: WalkLimits,
) -> HomeResult<SharedWritableFolders> {
    let home = std::fs::canonicalize(home).map_err(|error| HomeError::io(home, error))?;
    let root = open_dir_nofollow(&home).map_err(|error| HomeError::io(&home, error))?;
    let mut folders = Vec::new();
    let mut complete = true;
    match ensure_not_shared_writable(root.as_fd()) {
        Ok(()) => {}
        Err(error) if is_shared_writable_refusal(&error) => folders.push(home.clone()),
        Err(error) => return Err(HomeError::io(&home, error)),
    }

    // Walk und `open_beneath` hängen am selben geöffneten Verzeichnis.
    let mut walk = root
        .try_clone()
        .and_then(|fd| walk_beneath_fd(fd, limits))
        .map_err(|error| HomeError::io(&home, error))?;
    for entry in walk.by_ref() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                // Inzwischen verschwunden zählt nicht als Lücke.
                complete &= error.kind() == std::io::ErrorKind::NotFound;
                continue;
            }
        };
        if entry.entry_type != EntryType::Dir {
            continue;
        }
        let checked = open_beneath(root.as_fd(), &entry.rel_path, OpenMode::read_only())
            .and_then(|dir| ensure_not_shared_writable(dir.as_fd()));
        match checked {
            Ok(()) => {}
            Err(error) if is_shared_writable_refusal(&error) => {
                folders.push(home.join(&entry.rel_path));
            }
            Err(error) => complete &= error.kind() == std::io::ErrorKind::NotFound,
        }
    }
    complete &= walk.stopped().is_none();
    folders.sort();
    Ok(SharedWritableFolders { folders, complete })
}

/// Liest das Manifest; `None`, wenn es fehlt oder nicht lesbar/parsbar ist
/// (siehe Modul-Doku, „Fehlerverhalten“).
fn read_manifest(path: &Path) -> Option<BundleManifest> {
    let text = std::fs::read_to_string(path).ok()?;
    toml::from_str(&text).ok()
}

/// Schreibt das Manifest samt Kopfkommentar.
fn write_manifest(path: &Path, manifest: &BundleManifest) -> HomeResult<()> {
    let body = toml::to_string(manifest).map_err(|error| {
        HomeError::io(
            path,
            std::io::Error::other(format!("Bundle-Manifest nicht serialisierbar: {error}")),
        )
    })?;
    write_file(path, &format!("{MANIFEST_HEADER}{body}"))
}

/// SHA-256 als klein geschriebene Hex-Zeichenkette.
///
/// # Beschreibung
/// sha2 0.11 liefert ein `hybrid_array::Array` ohne `LowerHex`; die
/// Hex-Darstellung (bitgleich zu früher `format!("{:x}", …)`) wird deshalb
/// hier gebaut.
pub(crate) fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            // Schreiben in einen `String` kann nicht fehlschlagen.
            let _ = write!(out, "{byte:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    /// Ein frischer, leerer Root-Space im Temp-Verzeichnis.
    fn temp_home() -> TestResult<PathBuf> {
        let home =
            std::env::temp_dir().join(format!("harw-home-manifest-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&home).map_err(ctx("create temporary home"))?;
        Ok(home)
    }

    const V1: &[BundledFile] = &[BundledFile {
        relative_path: "skills/demo/instructions.md",
        contents: "Fassung 1\n",
    }];

    const V2: &[BundledFile] = &[BundledFile {
        relative_path: "skills/demo/instructions.md",
        contents: "Fassung 2\n",
    }];

    fn target(home: &Path) -> PathBuf {
        home.join("skills").join("demo").join("instructions.md")
    }

    fn read(path: &Path) -> TestResult<String> {
        std::fs::read_to_string(path).map_err(ctx("read file"))
    }

    fn chmod(path: &Path, mode: u32) -> TestResult {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(ctx("chmod"))
    }

    fn mode_of(path: &Path) -> TestResult<u32> {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path).map_err(ctx("metadata"))?;
        Ok(meta.permissions().mode() & 0o7777)
    }

    #[test]
    fn test_first_install_writes_files_and_manifest() -> TestResult {
        let home = temp_home()?;
        let sync = sync_bundle(&home, V1).map_err(ctx("install v1"))?;
        assert_eq!(sync.written, vec![target(&home)]);
        assert!(sync.updated.is_empty() && sync.conflicts.is_empty());
        assert_eq!(read(&target(&home))?, "Fassung 1\n");
        let manifest = read(&home.join(BUNDLE_MANIFEST_FILE))?;
        assert!(
            manifest.contains("skills/demo/instructions.md"),
            "{manifest}"
        );
        assert!(manifest.contains(&sha256_hex(b"Fassung 1\n")), "{manifest}");

        // Zweiter Lauf ohne Bundle-Änderung: nichts passiert.
        let again = sync_bundle(&home, V1).map_err(ctx("rerun v1"))?;
        assert_eq!(again, BundleSync::default());
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        Ok(())
    }

    #[test]
    fn test_unchanged_file_is_updated_to_the_new_bundle() -> TestResult {
        let home = temp_home()?;
        sync_bundle(&home, V1).map_err(ctx("install v1"))?;
        let sync = sync_bundle(&home, V2).map_err(ctx("install v2"))?;
        assert_eq!(sync.updated, vec![target(&home)]);
        assert!(sync.conflicts.is_empty());
        assert_eq!(read(&target(&home))?, "Fassung 2\n");
        assert!(!sidecar_path(&target(&home)).exists());
        let manifest = read(&home.join(BUNDLE_MANIFEST_FILE))?;
        assert!(manifest.contains(&sha256_hex(b"Fassung 2\n")), "{manifest}");
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        Ok(())
    }

    #[test]
    fn test_user_modified_file_is_kept_and_new_version_lands_beside_it() -> TestResult {
        let home = temp_home()?;
        sync_bundle(&home, V1).map_err(ctx("install v1"))?;
        std::fs::write(target(&home), "meine Fassung\n").map_err(ctx("user edit"))?;

        // Bundle unverändert: die Änderung der Nutzerin bleibt, keine Sidecar.
        let same = sync_bundle(&home, V1).map_err(ctx("rerun v1"))?;
        assert_eq!(same, BundleSync::default());
        assert!(!sidecar_path(&target(&home)).exists());

        // Bundle neu: Datei bleibt, neue Fassung liegt als .harw-neu daneben.
        let sync = sync_bundle(&home, V2).map_err(ctx("install v2"))?;
        let sidecar = sidecar_path(&target(&home));
        assert_eq!(sync.conflicts, vec![sidecar.clone()]);
        assert!(sync.updated.is_empty());
        assert_eq!(read(&target(&home))?, "meine Fassung\n");
        assert_eq!(read(&sidecar)?, "Fassung 2\n");
        assert!(
            sidecar
                .to_string_lossy()
                .ends_with("instructions.md.harw-neu")
        );

        // Wiederholung: die Sidecar ist schon aktuell, kein neuer Hinweis.
        let again = sync_bundle(&home, V2).map_err(ctx("rerun v2"))?;
        assert!(again.conflicts.is_empty());
        assert_eq!(read(&target(&home))?, "meine Fassung\n");
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        Ok(())
    }

    #[test]
    fn test_legacy_install_without_manifest_adopts_identical_and_protects_differing() -> TestResult
    {
        let home = temp_home()?;
        const LEGACY: &[BundledFile] = &[
            BundledFile {
                relative_path: "skills/same/instructions.md",
                contents: "gleich\n",
            },
            BundledFile {
                relative_path: "skills/other/instructions.md",
                contents: "neu\n",
            },
        ];
        let same = home.join("skills").join("same").join("instructions.md");
        let other = home.join("skills").join("other").join("instructions.md");
        for (path, text) in [(&same, "gleich\n"), (&other, "alt oder geändert\n")] {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(ctx("mkdir legacy"))?;
            }
            std::fs::write(path, text).map_err(ctx("write legacy"))?;
        }

        let sync = sync_bundle(&home, LEGACY).map_err(ctx("sync legacy"))?;
        assert!(sync.written.is_empty() && sync.updated.is_empty());
        assert_eq!(sync.conflicts, vec![sidecar_path(&other)]);
        assert_eq!(read(&other)?, "alt oder geändert\n");
        assert_eq!(read(&sidecar_path(&other))?, "neu\n");
        let manifest = read(&home.join(BUNDLE_MANIFEST_FILE))?;
        assert!(
            manifest.contains("skills/same/instructions.md"),
            "{manifest}"
        );
        assert!(
            !manifest.contains("skills/other/instructions.md"),
            "eine abweichende Alt-Datei stammt nicht nachweislich aus dem Bundle: {manifest}"
        );
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        Ok(())
    }

    #[test]
    fn test_update_keeps_the_mode_and_leaves_no_temporary_file() -> TestResult {
        use std::os::unix::fs::PermissionsExt;

        let home = temp_home()?;
        sync_bundle(&home, V1).map_err(ctx("install v1"))?;
        let path = target(&home);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))
            .map_err(ctx("chmod"))?;
        sync_bundle(&home, V2).map_err(ctx("install v2"))?;
        assert_eq!(read(&path)?, "Fassung 2\n");
        let mode = std::fs::metadata(&path)
            .map_err(ctx("metadata"))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o640);
        let directory = home.join("skills").join("demo");
        for entry in std::fs::read_dir(&directory).map_err(ctx("read dir"))? {
            let name = entry.map_err(ctx("entry"))?.file_name();
            assert!(!name.to_string_lossy().ends_with(".tmp"), "{name:?}");
        }
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        Ok(())
    }

    #[test]
    fn test_update_writes_through_a_symlink() -> TestResult {
        let home = temp_home()?;
        sync_bundle(&home, V1).map_err(ctx("install v1"))?;
        let path = target(&home);
        let moved = home.join("dotfiles.md");
        std::fs::rename(&path, &moved).map_err(ctx("move file"))?;
        std::os::unix::fs::symlink(&moved, &path).map_err(ctx("symlink"))?;

        let sync = sync_bundle(&home, V2).map_err(ctx("install v2"))?;
        assert_eq!(sync.updated, vec![path.clone()]);
        assert!(path.is_symlink());
        assert_eq!(read(&moved)?, "Fassung 2\n");
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        Ok(())
    }

    #[test]
    fn test_write_file_creates_the_target_of_a_dangling_symlink() -> TestResult {
        let home = temp_home()?;
        let linked = home.join("linked.md");
        let path = home.join("link.md");
        std::os::unix::fs::symlink(&linked, &path).map_err(ctx("symlink"))?;
        write_file(&path, "neu\n").map_err(ctx("write"))?;
        assert!(path.is_symlink());
        assert_eq!(read(&linked)?, "neu\n");
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        Ok(())
    }

    #[test]
    fn test_world_writable_folder_is_refused_by_name_until_the_remedy() -> TestResult {
        let home = temp_home()?;
        sync_bundle(&home, V1).map_err(ctx("install v1"))?;
        let demo = home.join("skills").join("demo");
        chmod(&home, 0o700)?;
        chmod(&home.join("skills"), 0o755)?;
        chmod(&demo, 0o777)?;
        let folder = std::fs::canonicalize(&demo).map_err(ctx("canonicalize"))?;

        let Err(error) = sync_bundle(&home, V2) else {
            return Err(TestError::Unexpected("Ablehnung erwartet".to_owned()));
        };
        let text = error.to_string();
        assert!(text.contains(&format!("Ordner {folder:?}")), "{text}");
        assert!(text.contains(&shared_writable_remedy(&folder)), "{text}");
        assert_eq!(read(&target(&home))?, "Fassung 1\n");
        assert_eq!(mode_of(&demo)?, 0o777, "Rechte bleiben unverändert");
        let listed = shared_writable_folders(&home).map_err(ctx("list"))?;
        assert_eq!(
            listed,
            SharedWritableFolders {
                folders: vec![folder],
                complete: true,
            }
        );

        // Nur `o+w` entfernt: nichts mehr gelistet, das Update läuft.
        chmod(&demo, 0o775)?;
        let listed = shared_writable_folders(&home).map_err(ctx("list again"))?;
        assert!(listed.folders.is_empty() && listed.complete, "{listed:?}");
        let sync = sync_bundle(&home, V2).map_err(ctx("install v2"))?;
        assert_eq!(sync.updated, vec![target(&home)]);
        assert_eq!(read(&target(&home))?, "Fassung 2\n");
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        Ok(())
    }

    #[test]
    fn test_linked_file_names_the_folder_of_the_link_target() -> TestResult {
        let home = temp_home()?;
        let outside = temp_home()?;
        chmod(&home, 0o700)?;
        let linked = outside.join("dotfile.md");
        std::fs::write(&linked, "alt\n").map_err(ctx("write"))?;
        let path = home.join("link.md");
        std::os::unix::fs::symlink(&linked, &path).map_err(ctx("symlink"))?;
        chmod(&outside, 0o777)?;

        let Err(error) = write_file(&path, "neu\n") else {
            return Err(TestError::Unexpected("Ablehnung erwartet".to_owned()));
        };
        let folder = std::fs::canonicalize(&outside).map_err(ctx("canonicalize"))?;
        let text = error.to_string();
        assert!(text.contains(&shared_writable_remedy(&folder)), "{text}");
        assert_eq!(read(&linked)?, "alt\n");
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        std::fs::remove_dir_all(&outside).map_err(ctx("cleanup outside"))?;
        Ok(())
    }

    #[test]
    fn test_listing_skips_linked_and_sticky_folders_and_includes_the_home() -> TestResult {
        let home = temp_home()?;
        let outside = temp_home()?;
        chmod(&home, 0o700)?;
        chmod(&outside, 0o777)?;
        std::os::unix::fs::symlink(&outside, home.join("link")).map_err(ctx("symlink"))?;
        let sticky = home.join("sticky");
        std::fs::create_dir(&sticky).map_err(ctx("mkdir"))?;
        chmod(&sticky, 0o1777)?;
        let listed = shared_writable_folders(&home).map_err(ctx("list"))?;
        assert!(listed.folders.is_empty() && listed.complete, "{listed:?}");

        chmod(&home, 0o777)?;
        let listed = shared_writable_folders(&home).map_err(ctx("list home"))?;
        let canonical = std::fs::canonicalize(&home).map_err(ctx("canonicalize"))?;
        assert_eq!(listed.folders, vec![canonical]);
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        std::fs::remove_dir_all(&outside).map_err(ctx("cleanup outside"))?;
        Ok(())
    }

    #[test]
    fn test_listing_reports_a_reached_limit_as_incomplete() -> TestResult {
        let home = temp_home()?;
        for name in ["a", "b", "c"] {
            std::fs::create_dir_all(home.join(name).join("nested")).map_err(ctx("mkdir"))?;
        }
        for (max_depth, max_entries) in [(32, 1), (1, 1_000)] {
            let limits = WalkLimits {
                max_depth,
                max_entries,
                deadline: None,
            };
            let listed = shared_writable_folders_within(&home, limits).map_err(ctx("list"))?;
            assert!(!listed.complete, "{max_depth}/{max_entries}: {listed:?}");
        }
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        Ok(())
    }

    #[test]
    fn test_remedy_quotes_the_folder_and_stays_on_one_line() {
        assert_eq!(
            shared_writable_remedy(Path::new("/a b/c'd")),
            r"chmod o-w '/a b/c'\''d'"
        );
        let odd = shared_writable_remedy(Path::new("/a\nb"));
        assert!(!odd.contains('\n'), "{odd:?}");
        assert!(odd.contains(r"/a\nb"), "{odd:?}");
    }

    #[test]
    fn test_corrupt_manifest_is_treated_as_missing_and_never_overwrites() -> TestResult {
        let home = temp_home()?;
        sync_bundle(&home, V1).map_err(ctx("install v1"))?;
        std::fs::write(home.join(BUNDLE_MANIFEST_FILE), "das ist [kein toml")
            .map_err(ctx("corrupt manifest"))?;
        let sync = sync_bundle(&home, V2).map_err(ctx("install v2"))?;
        assert!(sync.updated.is_empty());
        assert_eq!(read(&target(&home))?, "Fassung 1\n");
        assert_eq!(read(&sidecar_path(&target(&home)))?, "Fassung 2\n");
        std::fs::remove_dir_all(&home).map_err(ctx("cleanup"))?;
        Ok(())
    }
}
