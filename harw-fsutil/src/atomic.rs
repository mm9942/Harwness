//! Atomares Ersetzen von Dateiinhalten.
//!
//! Ablauf von [`write_atomic`]:
//!
//! 1. Elternverzeichnis einmal als Deskriptor öffnen; alle weiteren Schritte
//!    laufen dirfd-relativ (kein Wettlauf durch Umbenennen des Pfads). Ist
//!    das Verzeichnis für alle beschreibbar **ohne** Sticky-Bit, wird
//!    abgebrochen (siehe „Voraussetzung“ bei [`write_atomic`]).
//! 2. Tempdatei `.<name-präfix>.<pid>.<zähler>.<zufall>.tmp` im selben
//!    Verzeichnis mit `O_CREAT | O_EXCL | O_NOFOLLOW`, Rechte `0600`. Der
//!    Name ist höchstens `NAME_MAX` (255) Bytes lang; bei langen Zielnamen
//!    wird das Präfix gekürzt. `<zufall>` sind 64 Bit aus einem zufällig
//!    geschlüsselten SipHash (`std`-`RandomState`) über PID, Zähler, Uhrzeit
//!    und Versuch — ohne zusätzliche Abhängigkeit nicht vorhersagbar.
//! 3. Inhalt schreiben, `fchmod(mode)` (umask-unabhängig), `fsync`.
//! 4. Prüfen, dass der Tempname noch auf dieselbe Inode zeigt (`fstatat`
//!    ohne Symlink-Folge gegen `fstat` der Tempdatei), dann
//!    `renameat(tmp, name)`. `rename(2)` ersetzt einen Symlink am Ziel als
//!    Verzeichniseintrag — dem Symlink wird **nie** gefolgt.
//! 5. Optional `fsync` des Verzeichnisses.
//!
//! Scheitert ein Schritt vor dem `rename`, wird die Tempdatei entfernt und
//! das Ziel bleibt unverändert.
//!
//! Nur unter Linux: `stage_file_at` legt eine fertige Datei neben ihr Ziel und
//! übernimmt dabei alle Attribute einer vorhandenen Datei. Das `rename` macht
//! der Aufrufer selbst, etwa nach einem eigenen Protokolleintrag.

#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, CWD, Mode, OFlags};
use rustix::io::{Errno, retry_on_intr};

use crate::open::{invalid_input, mode_from_bits};
#[cfg(target_os = "linux")]
use crate::open::{same_file_at, validate_entry_name};

/// Maximale Länge eines Verzeichniseintrags in Bytes (`NAME_MAX` unter Linux
/// und den gängigen Unix-Dateisystemen).
pub(crate) const NAME_MAX: usize = 255;

/// Obergrenze für Namenskollisionen (`EEXIST`) beim Anlegen der Tempdatei.
const MAX_TEMP_ATTEMPTS: u32 = 64;

/// Prozessweiter Zähler für eindeutige Tempnamen.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Optionen für [`write_atomic`].
///
/// # Examples
/// ```rust
/// use harw_fsutil::AtomicWriteOptions;
///
/// let opts = AtomicWriteOptions::private();
/// assert_eq!(opts, AtomicWriteOptions { mode: 0o600, fsync_dir: true });
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomicWriteOptions {
    /// Endgültige Rechte-Bits der Zieldatei (`& 0o7777`, per `fchmod` gesetzt,
    /// also unabhängig vom `umask`).
    pub mode: u32,
    /// Nach dem `rename` das Elternverzeichnis `fsync`en, damit der neue
    /// Verzeichniseintrag einen Absturz übersteht.
    pub fsync_dir: bool,
}

impl AtomicWriteOptions {
    /// `0600` mit Verzeichnis-`fsync` — Default für Secrets und Zustand.
    #[must_use]
    pub const fn private() -> Self {
        Self {
            mode: 0o600,
            fsync_dir: true,
        }
    }

    /// Beliebige Rechte mit Verzeichnis-`fsync`.
    #[must_use]
    pub const fn with_mode(mode: u32) -> Self {
        Self {
            mode,
            fsync_dir: true,
        }
    }
}

/// Ersetzt den Inhalt von `path` atomar durch `bytes`.
///
/// Nur das **letzte** Pfadglied ist symlinkfest: Elternverzeichnisse werden
/// normal aufgelöst (einmalig, danach dirfd-relativ). Ist `path` selbst ein
/// Symlink, wird der Symlink durch eine reguläre Datei ersetzt; sein Ziel
/// bleibt unberührt.
///
/// # Voraussetzung
/// Das Elternverzeichnis darf **nicht von Dritten beschreibbar** sein
/// (typisch `0700`/`0755` des eigenen Benutzers). Wer dort Einträge anlegen
/// oder entfernen darf, kann Tempnamen vorbelegen (Abbruch nach 64
/// Kollisionen) oder die Tempdatei zwischen Anlegen und `rename` durch einen
/// Symlink ersetzen, den `rename` dann ans Ziel stellt. Gegenmaßnahmen im
/// Rahmen dieser Voraussetzung:
/// - Für alle beschreibbare Verzeichnisse ohne Sticky-Bit (`o+w`, kein
///   `S_ISVTX`) werden mit `PermissionDenied` abgelehnt. Mit Sticky-Bit (z. B.
///   `/tmp`, `1777`) darf niemand außer dem Eigentümer die Tempdatei
///   entfernen oder umbenennen; Vorbelegen bleibt dort möglich (nur DoS).
/// - Der Tempname enthält 64 Zufallsbits, und `O_EXCL | O_NOFOLLOW` verhindert,
///   dass ein vorbelegter Name oder Symlink übernommen wird.
/// - Unmittelbar vor dem `rename` wird geprüft, dass der Tempname noch die
///   eigene Inode bezeichnet; sonst Fehler (`ErrorKind::Other`), das Ziel
///   bleibt unverändert. Ein Restfenster zwischen dieser Prüfung und dem
///   `rename` bleibt — daher die Voraussetzung.
///
/// Gruppen-Schreibrechte und ACLs werden **nicht** geprüft; sie fallen unter
/// die Voraussetzung.
///
/// # Fehlersemantik
/// - Fehler **vor** dem `rename` (Öffnen, Anlegen, Schreiben, `fchmod`,
///   Datei-`fsync`, `rename` selbst): Tempdatei wird best-effort entfernt,
///   das Ziel ist unverändert.
/// - Fehler **nach** dem `rename` gibt es nur mit `fsync_dir == true`: Der
///   Verzeichnis-`fsync` ist gescheitert. Der neue Inhalt ist dann bereits
///   sichtbar (Ziel ersetzt), aber seine Dauerhaftigkeit über einen Absturz
///   ist nicht garantiert; der Aufrufer darf weder den alten noch den neuen
///   Stand als persistiert annehmen. `EINVAL` beim Verzeichnis-`fsync`
///   (Dateisystem unterstützt ihn nicht) wird ignoriert.
/// - Mit `fsync_dir == false` wird kein Verzeichnis-`fsync` ausgeführt.
///
/// # Errors
/// `InvalidInput`, wenn `path` kein letztes normales Glied hat (z. B. `/`
/// oder `..`); `PermissionDenied`, wenn das Elternverzeichnis für alle
/// beschreibbar ist und kein Sticky-Bit hat; `Other`, wenn die Tempdatei vor
/// dem `rename` ersetzt wurde; `EISDIR` u. ä., wenn das Ziel ein Verzeichnis
/// ist; sonst der `errno` des jeweiligen Syscalls.
///
/// # Examples
/// ```rust,no_run
/// use harw_fsutil::{AtomicWriteOptions, write_atomic};
/// use std::path::Path;
///
/// write_atomic(
///     Path::new("/home/user/.harw/state.json"),
///     br#"{"version":1}"#,
///     AtomicWriteOptions { mode: 0o644, fsync_dir: false },
/// )?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn write_atomic(path: &Path, bytes: &[u8], opts: AtomicWriteOptions) -> io::Result<()> {
    match write_atomic_with_outcome(path, bytes, opts)? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(error) => Err(error),
    }
}

/// A successful rename, with an explicit warning if directory syncing failed.
#[derive(Debug)]
pub enum AtomicWriteOutcome {
    /// The replacement committed without a reported synchronization failure.
    Committed,
    /// The replacement committed, but its durability across a crash is uncertain.
    DurabilityUncertain(io::Error),
}

/// Atomically replace a file and distinguish pre-commit errors from sync warnings.
///
/// An error means rename did not commit. Both successful outcomes mean the new
/// bytes are visible; callers must publish them even if directory syncing failed.
pub fn write_atomic_with_outcome(
    path: &Path,
    bytes: &[u8],
    opts: AtomicWriteOptions,
) -> io::Result<AtomicWriteOutcome> {
    write_atomic_with_sync(path, bytes, opts, sync_parent)
}

/// Replace a single entry relative to an already opened parent directory.
/// The write, rename and directory sync use that same descriptor even if its
/// former pathname is replaced. The caller must control directory access.
pub fn write_atomic_at_with_outcome(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    bytes: &[u8],
    opts: AtomicWriteOptions,
) -> io::Result<AtomicWriteOutcome> {
    write_atomic_at_checked(dir, name, bytes, opts, || Ok(()))
}

/// Recheck a deadline or other already-held authority after the temporary
/// file is synced and before publishing it. The check must be quick and
/// must not change the directory. All writes use the same parent descriptor.
///
/// # Errors
/// A failed check leaves the previous target unchanged. Other errors and
/// sync warnings follow [`write_atomic_at_with_outcome`].
pub fn write_atomic_at_checked(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    bytes: &[u8],
    opts: AtomicWriteOptions,
    commit_ok: impl FnOnce() -> io::Result<()>,
) -> io::Result<AtomicWriteOutcome> {
    write_atomic_at_with_sync(
        dir,
        name,
        opts,
        sync_parent,
        |file| file.write_all(bytes),
        commit_ok,
    )
}

/// Streams a validated file into an exclusive temporary entry in the open
/// directory. A writer error leaves the previous target unchanged.
pub fn write_atomic_file_at_with_outcome(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    opts: AtomicWriteOptions,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<AtomicWriteOutcome> {
    write_atomic_at_with_sync(dir, name, opts, sync_parent, write, || Ok(()))
}

fn write_atomic_with_sync(
    path: &Path,
    bytes: &[u8],
    opts: AtomicWriteOptions,
    sync: impl FnOnce(BorrowedFd<'_>) -> io::Result<()>,
) -> io::Result<AtomicWriteOutcome> {
    let name = match path.components().next_back() {
        Some(Component::Normal(name)) => name,
        _ => return Err(invalid_input("write_atomic: Pfad ohne Dateinamen")),
    };
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let dir = retry_on_intr(|| rustix::fs::openat(CWD, parent, dir_flags, Mode::empty()))?;
    write_atomic_at_with_sync(
        dir.as_fd(),
        name,
        opts,
        sync,
        |file| file.write_all(bytes),
        || Ok(()),
    )
}

fn write_atomic_at_with_sync(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    opts: AtomicWriteOptions,
    sync: impl FnOnce(BorrowedFd<'_>) -> io::Result<()>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    commit_ok: impl FnOnce() -> io::Result<()>,
) -> io::Result<AtomicWriteOutcome> {
    let mut parts = Path::new(name).components();
    if parts.next() != Some(Component::Normal(name)) || parts.next().is_some() {
        return Err(invalid_input("write_atomic_at: expected one file name"));
    }
    ensure_not_shared_writable(dir)?;

    let (temp_name, file) = create_temp(dir, name)?;
    let temp_stat = match rustix::fs::fstat(&file) {
        Ok(stat) => stat,
        Err(errno) => {
            remove_temp(dir, &temp_name);
            return Err(errno.into());
        }
    };
    if let Err(err) = fill_temp(file, opts.mode, write) {
        remove_temp(dir, &temp_name);
        return Err(err);
    }
    // Wurde der Tempname inzwischen ersetzt, gehört der Eintrag nicht mehr uns:
    // nicht entfernen, nicht umbenennen.
    match retry_on_intr(|| rustix::fs::statat(dir, &temp_name, AtFlags::SYMLINK_NOFOLLOW)) {
        Ok(stat) if stat.st_dev == temp_stat.st_dev && stat.st_ino == temp_stat.st_ino => {}
        Ok(_) => {
            return Err(io::Error::other(
                "write_atomic: Tempdatei wurde vor dem rename ersetzt",
            ));
        }
        Err(errno) => return Err(errno.into()),
    }
    if let Err(error) = commit_ok() {
        remove_temp(dir, &temp_name);
        return Err(error);
    }
    if let Err(errno) = retry_on_intr(|| rustix::fs::renameat(dir, &temp_name, dir, name)) {
        remove_temp(dir, &temp_name);
        return Err(errno.into());
    }
    if opts.fsync_dir
        && let Err(error) = sync(dir)
    {
        return Ok(AtomicWriteOutcome::DurabilityUncertain(error));
    }
    Ok(AtomicWriteOutcome::Committed)
}

fn sync_parent(dir: BorrowedFd<'_>) -> io::Result<()> {
    match retry_on_intr(|| rustix::fs::fsync(dir)) {
        Ok(()) | Err(Errno::INVAL) => Ok(()),
        Err(errno) => Err(errno.into()),
    }
}

/// Ursache der Ablehnung durch [`ensure_not_shared_writable`].
///
/// Ohne Pfad: der Fehler erreicht viele Aufrufer und deren Protokolle.
#[derive(Debug)]
struct SharedWritableDirectory;

impl std::fmt::Display for SharedWritableDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "write_atomic: Zielverzeichnis ist für alle beschreibbar und hat kein Sticky-Bit \
             (Abhilfe: chmod o-w auf dieses Verzeichnis)",
        )
    }
}

impl std::error::Error for SharedWritableDirectory {}

/// `true`, wenn `error` die Ablehnung aus [`ensure_not_shared_writable`] ist.
///
/// Aufrufer, die den Ordner kennen und nennen dürfen, unterscheiden sie so von
/// anderen Rechtefehlern.
#[must_use]
pub fn is_shared_writable_refusal(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<SharedWritableDirectory>())
}

/// Lehnt ein für alle beschreibbares Verzeichnis ohne Sticky-Bit ab.
///
/// Dort könnte jedes Konto eine Tempdatei vor dem `rename` austauschen (siehe
/// „Voraussetzung“ bei [`write_atomic`]).
///
/// # Errors
/// `PermissionDenied` ohne `errno` für ein solches Verzeichnis (erkennbar mit
/// [`is_shared_writable_refusal`]), sonst der `errno` von `fstat(2)`.
pub fn ensure_not_shared_writable(dir: BorrowedFd<'_>) -> io::Result<()> {
    let mode = Mode::from_raw_mode(rustix::fs::fstat(dir)?.st_mode);
    if mode.contains(Mode::WOTH) && !mode.contains(Mode::SVTX) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            SharedWritableDirectory,
        ));
    }
    Ok(())
}

/// Why [`stage_file_at`] left no file behind.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub enum StageError {
    /// Owner, group, mode, ACL or another extended attribute of the existing
    /// file cannot be kept, or the file is privileged and must not be replaced.
    Attributes,
    /// Any other failure of the file system or of the writer.
    Io(io::Error),
}

#[cfg(target_os = "linux")]
impl From<io::Error> for StageError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(target_os = "linux")]
impl std::fmt::Display for StageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Attributes => f.write_str("the attributes of the file cannot be kept"),
            Self::Io(error) => write!(f, "the file cannot be staged: {error}"),
        }
    }
}

#[cfg(target_os = "linux")]
impl std::error::Error for StageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Attributes => None,
            Self::Io(error) => Some(error),
        }
    }
}

/// Attributes that bind a file to its content or make it privileged.
#[cfg(target_os = "linux")]
const PRIVILEGED_ATTRIBUTES: [&str; 3] = ["security.capability", "security.ima", "security.evm"];

/// Largest list of names and largest value of extended attributes on Linux.
#[cfg(target_os = "linux")]
const ATTRIBUTE_BUFFER: usize = 64 * 1024;

/// Owner, group, mode and all extended attributes, including the ACL.
#[cfg(target_os = "linux")]
#[derive(PartialEq, Eq)]
struct Attributes {
    uid: u32,
    gid: u32,
    mode: u32,
    extended: BTreeMap<OsString, Vec<u8>>,
}

#[cfg(target_os = "linux")]
impl Attributes {
    fn of(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        let mut buffer = vec![0; ATTRIBUTE_BUFFER];
        let listed = match retry_on_intr(|| rustix::fs::flistxattr(file, &mut buffer[..])) {
            Ok(length) => buffer[..length].to_vec(),
            // The file system has no extended attributes.
            Err(Errno::OPNOTSUPP) => Vec::new(),
            Err(errno) => return Err(errno.into()),
        };
        let mut extended = BTreeMap::new();
        for name in listed.split(|byte| *byte == 0).filter(|n| !n.is_empty()) {
            let name = OsStr::from_bytes(name);
            let length = retry_on_intr(|| rustix::fs::fgetxattr(file, name, &mut buffer[..]))?;
            extended.insert(name.to_owned(), buffer[..length].to_vec());
        }
        Ok(Self {
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode() & 0o7777,
            extended,
        })
    }

    /// Gives `file` these attributes. The mode comes last, because a read-only
    /// mode would refuse user attributes.
    fn give_to(&self, file: &File) -> io::Result<()> {
        let current = Self::of(file)?;
        let uid = (current.uid != self.uid).then_some(self.uid);
        let gid = (current.gid != self.gid).then_some(self.gid);
        if uid.is_some() || gid.is_some() {
            std::os::unix::fs::fchown(file, uid, gid)?;
        }
        // For example the default ACL of the folder.
        for name in current.extended.keys() {
            if !self.extended.contains_key(name) {
                retry_on_intr(|| rustix::fs::fremovexattr(file, name.as_os_str()))?;
            }
        }
        for (name, value) in &self.extended {
            if current.extended.get(name) != Some(value) {
                retry_on_intr(|| {
                    rustix::fs::fsetxattr(
                        file,
                        name.as_os_str(),
                        value,
                        rustix::fs::XattrFlags::empty(),
                    )
                })?;
            }
        }
        file.set_permissions(Permissions::from_mode(self.mode & 0o1777))
    }
}

/// An error while attributes are read or copied. A full disk stays an I/O error.
#[cfg(target_os = "linux")]
fn attribute_error(error: io::Error) -> StageError {
    match Errno::from_io_error(&error) {
        Some(
            Errno::PERM
            | Errno::ACCESS
            | Errno::OPNOTSUPP
            | Errno::INVAL
            | Errno::RANGE
            | Errno::TOOBIG
            | Errno::NODATA,
        ) => StageError::Attributes,
        _ => StageError::Io(error),
    }
}

/// Writes a complete, synced file under the new name `temp` in `dir`. The
/// caller moves it to its target, for example after a journal entry.
///
/// With `like` the file gets owner, group, mode, ACL and all other extended
/// attributes of that file, which must be open for reading. Without `like` it
/// gets the usual mode of a new file from the umask and the default ACL of
/// `dir`. The returned handle is open for writing.
///
/// `dir` has the same precondition as at [`write_atomic`].
///
/// # Errors
/// [`StageError::Attributes`] if not every attribute can be kept, and for a
/// `like` with set-uid, set-gid, file capabilities or an integrity signature.
/// Otherwise [`StageError::Io`], also for a `temp` that already exists. After
/// an error this call leaves no file behind.
#[cfg(target_os = "linux")]
pub fn stage_file_at(
    dir: BorrowedFd<'_>,
    temp: &OsStr,
    like: Option<&File>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<File, StageError> {
    let temp = validate_entry_name(Path::new(temp))?;
    ensure_not_shared_writable(dir)?;
    let wanted = like
        .map(Attributes::of)
        .transpose()
        .map_err(attribute_error)?;
    if wanted.as_ref().is_some_and(|wanted| {
        wanted.mode & 0o6000 != 0
            || PRIVILEGED_ATTRIBUTES
                .iter()
                .any(|name| wanted.extended.contains_key(OsStr::new(name)))
    }) {
        return Err(StageError::Attributes);
    }
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mode = mode_from_bits(if wanted.is_some() { 0o600 } else { 0o666 });
    let fd =
        retry_on_intr(|| rustix::fs::openat(dir, temp, flags, mode)).map_err(io::Error::from)?;
    let mut file = File::from(fd);
    let staged = fill_staged(dir, temp, &mut file, wanted.as_ref(), write);
    if let Err(error) = staged {
        // A name that somebody else has taken over is not ours to remove.
        if matches!(same_file_at(dir, Path::new(temp), &file), Ok(true)) {
            remove_temp(dir, temp);
        }
        return Err(error);
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
fn fill_staged(
    dir: BorrowedFd<'_>,
    temp: &OsStr,
    file: &mut File,
    wanted: Option<&Attributes>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<(), StageError> {
    write(file)?;
    if let Some(wanted) = wanted {
        wanted.give_to(file).map_err(attribute_error)?;
        if Attributes::of(file).map_err(attribute_error)? != *wanted {
            return Err(StageError::Attributes);
        }
    }
    file.sync_all()?;
    if !same_file_at(dir, Path::new(temp), file)? {
        return Err(io::Error::other("stage_file_at: the staged file was replaced").into());
    }
    Ok(())
}

/// Legt die Tempdatei exklusiv an; wiederholt bei Namenskollision.
fn create_temp(dir: BorrowedFd<'_>, target: &OsStr) -> io::Result<(OsString, File)> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let create_mode = mode_from_bits(0o600);
    let mut attempt = 0;
    loop {
        let candidate = temp_name(target, attempt);
        match retry_on_intr(|| rustix::fs::openat(dir, &candidate, flags, create_mode)) {
            Ok(fd) => return Ok((candidate, File::from(fd))),
            Err(Errno::EXIST) if attempt + 1 < MAX_TEMP_ATTEMPTS => attempt += 1,
            Err(errno) => return Err(errno.into()),
        }
    }
}

/// Schreibt, setzt Rechte und synchronisiert die Tempdatei.
fn fill_temp(
    mut file: File,
    mode: u32,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    write(&mut file)?;
    file.set_permissions(Permissions::from_mode(mode & 0o7777))?;
    file.sync_all()
}

/// Entfernt die Tempdatei best-effort; der ursprüngliche Fehler hat Vorrang.
fn remove_temp(dir: BorrowedFd<'_>, temp_name: &OsStr) {
    // Ein Fehler hier ist nicht behebbar und nicht wichtiger als der
    // Ursprungsfehler, deshalb wird er bewusst verworfen.
    let _ = rustix::fs::unlinkat(dir, temp_name, AtFlags::empty());
}

/// Erzeugt `.<präfix>.<pid>.<zähler>.<zufall>.tmp` mit höchstens
/// [`NAME_MAX`] Bytes; das Präfix ist der (ggf. gekürzte) Zielname, `<zufall>`
/// genau 16 Hex-Ziffern (siehe [`random_salt`]). Der Suffix ist höchstens
/// 47 Bytes lang.
pub(crate) fn temp_name(target: &OsStr, attempt: u32) -> OsString {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let salt = random_salt(pid, counter, attempt);
    let suffix = format!(".{pid:x}.{counter:x}.{salt:016x}.tmp");
    let budget = NAME_MAX.saturating_sub(1 + suffix.len());
    let target = target.as_bytes();
    let prefix = &target[..target.len().min(budget)];

    let mut name = Vec::with_capacity(1 + prefix.len() + suffix.len());
    name.push(b'.');
    name.extend_from_slice(prefix);
    name.extend_from_slice(suffix.as_bytes());
    OsString::from_vec(name)
}

/// 64 nicht vorhersagbare Bits ohne zusätzliche Abhängigkeit.
///
/// `RandomState::new()` wird aus Betriebssystem-Zufall geschlüsselt (je Thread
/// einmal, danach mit verändertem Schlüssel je Aufruf); der daraus gebaute
/// SipHash über PID, Zähler, Uhrzeit und Versuch ist ohne Kenntnis des
/// Schlüssels nicht vorhersagbar. Keine kryptographische Zusage — die
/// Sicherheit ruht auf `O_EXCL | O_NOFOLLOW` und der dokumentierten
/// Voraussetzung an das Verzeichnis.
fn random_salt(pid: u32, counter: u64, attempt: u32) -> u64 {
    let (secs, nanos) = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or((0, 0), |elapsed| {
            (elapsed.as_secs(), elapsed.subsec_nanos())
        });
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(pid);
    hasher.write_u64(counter);
    hasher.write_u64(secs);
    hasher.write_u32(nanos);
    hasher.write_u32(attempt);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use std::os::unix::fs::symlink;

    fn dir_names(dir: &Path) -> TestResult<Vec<OsString>> {
        let mut names: Vec<OsString> = std::fs::read_dir(dir)?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    #[test]
    fn directory_sync_failure_reports_committed_replacement() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, b"old")?;
        let outcome = write_atomic_with_sync(&path, b"new", AtomicWriteOptions::private(), |_| {
            // This callback runs at the actual directory-sync boundary, after rename.
            assert_eq!(std::fs::read(&path)?, b"new");
            Err(io::Error::other("injected parent-directory fsync failure"))
        })?;
        assert!(matches!(
            outcome,
            AtomicWriteOutcome::DurabilityUncertain(_)
        ));
        assert_eq!(std::fs::read(&path)?, b"new");
        assert_eq!(dir_names(tmp.path())?, vec![OsString::from("config.toml")]);
        Ok(())
    }

    #[test]
    fn refused_publication_keeps_prior_bytes_and_removes_the_synced_temporary_file() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("artifact");
        std::fs::write(&path, b"prior")?;
        let directory = crate::open_dir_nofollow(tmp.path())?;
        let mut checked = false;
        let result = write_atomic_at_checked(
            directory.as_fd(),
            OsStr::new("artifact"),
            b"new",
            AtomicWriteOptions::private(),
            || {
                assert_eq!(std::fs::read(&path)?, b"prior");
                assert_eq!(std::fs::read_dir(tmp.path())?.count(), 2);
                checked = true;
                Err(io::ErrorKind::PermissionDenied.into())
            },
        );
        assert!(checked);
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
        assert_eq!(std::fs::read(path)?, b"prior");
        assert_eq!(dir_names(tmp.path())?, vec![OsString::from("artifact")]);
        Ok(())
    }

    #[test]
    fn streamed_atomic_validation_preserves_existing_object() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("artifact");
        std::fs::write(&path, b"prior artifact")?;
        let directory = crate::open_dir_nofollow(tmp.path())?;
        let result = write_atomic_file_at_with_outcome(
            directory.as_fd(),
            OsStr::new("artifact"),
            AtomicWriteOptions::private(),
            |file| {
                file.write_all(b"changed while reading")?;
                Err(io::Error::other("stream digest mismatch"))
            },
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(path)?, b"prior artifact");
        assert_eq!(dir_names(tmp.path())?, vec![OsString::from("artifact")]);
        Ok(())
    }

    #[test]
    fn schreibt_neue_datei_mit_mode() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("state.json");
        write_atomic(&path, b"eins", AtomicWriteOptions::private())?;
        assert_eq!(std::fs::read(&path)?, b"eins");
        let meta = std::fs::symlink_metadata(&path)?;
        assert_eq!(meta.permissions().mode() & 0o7777, 0o600);

        write_atomic(
            &path,
            b"zwei",
            AtomicWriteOptions {
                mode: 0o644,
                fsync_dir: false,
            },
        )
        .map_err(ctx("overwrite"))?;
        assert_eq!(std::fs::read(&path)?, b"zwei");
        let meta = std::fs::symlink_metadata(&path)?;
        assert_eq!(meta.permissions().mode() & 0o7777, 0o644);
        assert_eq!(dir_names(tmp.path())?, vec![OsString::from("state.json")]);
        Ok(())
    }

    #[test]
    fn ersetzt_ziel_symlink_statt_ihm_zu_folgen() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let victim = tmp.path().join("victim");
        std::fs::write(&victim, b"original")?;
        let target = tmp.path().join("target");
        symlink(&victim, &target)?;

        write_atomic(&target, b"neu", AtomicWriteOptions::private())?;

        let meta = std::fs::symlink_metadata(&target)?;
        assert!(meta.file_type().is_file(), "Symlink muss ersetzt sein");
        assert_eq!(std::fs::read(&target)?, b"neu");
        assert_eq!(std::fs::read(&victim)?, b"original");
        Ok(())
    }

    #[test]
    fn ersetzt_dangling_symlink_ohne_ziel_anzulegen() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let target = tmp.path().join("target");
        symlink(tmp.path().join("fehlt"), &target)?;
        write_atomic(&target, b"neu", AtomicWriteOptions::private())?;
        assert!(std::fs::symlink_metadata(&target)?.is_file());
        assert!(!tmp.path().join("fehlt").exists());
        Ok(())
    }

    #[test]
    fn tempname_bleibt_unter_name_max() {
        let long = OsString::from("a".repeat(NAME_MAX));
        let name = temp_name(&long, 7);
        assert!(
            name.as_bytes().len() <= NAME_MAX,
            "{}",
            name.as_bytes().len()
        );
        assert!(name.as_bytes().starts_with(b".aaa"));
        assert!(name.as_bytes().ends_with(b".tmp"));

        let short = temp_name(OsStr::new("x"), 0);
        assert!(short.as_bytes().starts_with(b".x."));
        assert_ne!(
            temp_name(OsStr::new("x"), 0),
            short,
            "Zähler macht Namen eindeutig"
        );
    }

    /// R2-09: Der Tempname trägt 16 Hex-Ziffern Zufall; zwei Namen
    /// unterscheiden sich darin (Kollision mit Wahrscheinlichkeit 2^-64).
    #[test]
    fn tempname_hat_zufallsanteil() -> TestResult {
        let salt_of = |name: &OsStr| -> TestResult<String> {
            let text = name.to_str().ok_or(TestError::Missing("ascii"))?.to_owned();
            let parts: Vec<&str> = text.rsplitn(3, '.').collect();
            // rsplitn: ["tmp", "<zufall>", ".x.<pid>.<zähler>"]
            assert_eq!(parts.first(), Some(&"tmp"), "{text}");
            parts
                .get(1)
                .map(|salt| (*salt).to_owned())
                .ok_or(TestError::Missing("zufall"))
        };
        let first = salt_of(temp_name(OsStr::new("x"), 0).as_os_str())?;
        let second = salt_of(temp_name(OsStr::new("x"), 0).as_os_str())?;
        for salt in [&first, &second] {
            assert_eq!(salt.len(), 16, "{salt}");
            assert!(salt.bytes().all(|byte| byte.is_ascii_hexdigit()), "{salt}");
        }
        assert_ne!(first, second);
        let long = temp_name(OsStr::new(&"y".repeat(NAME_MAX)), u32::MAX);
        assert_eq!(long.as_bytes().len(), NAME_MAX);
        Ok(())
    }

    /// R2-09: Für alle beschreibbares Verzeichnis ohne Sticky-Bit wird
    /// abgelehnt; mit Sticky-Bit oder ohne `o+w` geschrieben.
    #[test]
    fn weltbeschreibbares_verzeichnis_ohne_sticky_wird_abgelehnt() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let shared = tmp.path().join("shared");
        std::fs::create_dir(&shared)?;
        let target = shared.join("state");
        let chmod = |mode: u32| -> io::Result<()> {
            std::fs::set_permissions(&shared, Permissions::from_mode(mode))
        };

        chmod(0o777)?;
        let Err(err) = write_atomic(&target, b"x", AtomicWriteOptions::private()) else {
            return Err(TestError::Unexpected("Err erwartet".into()));
        };
        let after_reject = dir_names(&shared)?;
        chmod(0o1777)?;
        let sticky = write_atomic(&target, b"sticky", AtomicWriteOptions::private());
        chmod(0o770)?;
        let group = write_atomic(&target, b"gruppe", AtomicWriteOptions::private());
        chmod(0o700)?;

        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(is_shared_writable_refusal(&err), "{err:?}");
        assert!(err.raw_os_error().is_none(), "{err:?}");
        assert!(err.to_string().contains("chmod o-w"), "{err}");
        assert!(!is_shared_writable_refusal(
            &io::ErrorKind::PermissionDenied.into()
        ));
        assert!(after_reject.is_empty(), "keine Tempreste: {after_reject:?}");
        sticky.map_err(ctx("Sticky-Bit erlaubt"))?;
        group.map_err(ctx("ohne o+w erlaubt"))?;
        assert_eq!(std::fs::read(&target)?, b"gruppe");
        assert_eq!(dir_names(&shared)?, vec![OsString::from("state")]);
        Ok(())
    }

    #[test]
    fn langer_dateiname_wird_geschrieben() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let name = "b".repeat(NAME_MAX);
        let path = tmp.path().join(&name);
        write_atomic(&path, b"lang", AtomicWriteOptions::private())?;
        assert_eq!(std::fs::read(&path)?, b"lang");
        assert_eq!(dir_names(tmp.path())?, vec![OsString::from(name)]);
        Ok(())
    }

    #[test]
    fn ziel_verzeichnis_scheitert_ohne_reste() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("sub");
        std::fs::create_dir(&path)?;
        let Err(_) = write_atomic(&path, b"x", AtomicWriteOptions::private()) else {
            return Err(TestError::Unexpected("Err erwartet".into()));
        };
        assert_eq!(dir_names(tmp.path())?, vec![OsString::from("sub")]);
        assert!(std::fs::symlink_metadata(&path)?.is_dir());
        Ok(())
    }

    #[test]
    fn ungueltige_pfade() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let Err(err) = write_atomic(Path::new("/"), b"x", AtomicWriteOptions::private()) else {
            return Err(TestError::Unexpected("Err erwartet".into()));
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let parent = tmp.path().join("..");
        let Err(err) = write_atomic(&parent, b"x", AtomicWriteOptions::private()) else {
            return Err(TestError::Unexpected("Err erwartet".into()));
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let missing = tmp.path().join("fehlt/datei");
        let Err(err) = write_atomic(&missing, b"x", AtomicWriteOptions::private()) else {
            return Err(TestError::Unexpected("Err erwartet".into()));
        };
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    mod staging {
        use super::*;

        const ACCESS_ACL: &str = "system.posix_acl_access";
        const DEFAULT_ACL: &str = "system.posix_acl_default";

        /// `false`: the file system of the test has no such attribute.
        fn set(file: &File, name: &str, value: &[u8]) -> TestResult<bool> {
            match rustix::fs::fsetxattr(file, name, value, rustix::fs::XattrFlags::empty()) {
                Ok(()) => Ok(true),
                Err(Errno::OPNOTSUPP) => Ok(false),
                Err(errno) => Err(io::Error::from(errno).into()),
            }
        }

        /// Read access for one more account, with the mode bits 0640.
        fn acl() -> Vec<u8> {
            let mut value = 2_u32.to_le_bytes().to_vec();
            for (tag, rights, id) in [
                (0x01_u16, 6_u16, u32::MAX),
                (0x02, 4, 12345),
                (0x04, 4, u32::MAX),
                (0x10, 4, u32::MAX),
                (0x20, 0, u32::MAX),
            ] {
                value.extend_from_slice(&tag.to_le_bytes());
                value.extend_from_slice(&rights.to_le_bytes());
                value.extend_from_slice(&id.to_le_bytes());
            }
            value
        }

        fn mode(path: &Path) -> TestResult<u32> {
            Ok(std::fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
        }

        fn stage(dir: &Path, like: Option<&File>) -> Result<File, StageError> {
            let dir = crate::open_dir_nofollow(dir)?;
            stage_file_at(dir.as_fd(), OsStr::new(".new"), like, |file| {
                file.write_all(b"new")
            })
        }

        fn staged(dir: &Path, like: Option<&File>) -> TestResult<File> {
            stage(dir, like).map_err(ctx("stage"))
        }

        #[test]
        fn a_replacement_keeps_mode_attributes_and_acl() -> TestResult {
            let tmp = tempfile::tempdir()?;
            let old = tmp.path().join("old");
            std::fs::write(&old, b"old")?;
            let like = File::open(&old)?;
            let user = set(&like, "user.note", b"kept")?;
            let acl_set = set(&like, ACCESS_ACL, &acl())?;
            if !acl_set {
                std::fs::set_permissions(&old, Permissions::from_mode(0o640))?;
            }
            let file = staged(tmp.path(), Some(&like))?;
            let new = tmp.path().join(".new");
            assert_eq!(std::fs::read(&new)?, b"new");
            assert_eq!(mode(&new)?, 0o640);
            let kept = Attributes::of(&file)?;
            assert!(kept == Attributes::of(&like)?);
            assert_eq!(kept.extended.contains_key(OsStr::new("user.note")), user);
            assert_eq!(kept.extended.contains_key(OsStr::new(ACCESS_ACL)), acl_set);
            assert_eq!(std::fs::read(&old)?, b"old");
            Ok(())
        }

        #[test]
        fn a_read_only_file_keeps_its_user_attributes() -> TestResult {
            let tmp = tempfile::tempdir()?;
            let old = tmp.path().join("old");
            std::fs::write(&old, b"old")?;
            let like = File::open(&old)?;
            set(&like, "user.note", b"kept")?;
            std::fs::set_permissions(&old, Permissions::from_mode(0o400))?;
            let file = staged(tmp.path(), Some(&like))?;
            assert_eq!(mode(&tmp.path().join(".new"))?, 0o400);
            assert!(Attributes::of(&file)? == Attributes::of(&like)?);
            Ok(())
        }

        #[test]
        fn an_inherited_default_acl_is_removed_from_a_replacement() -> TestResult {
            let tmp = tempfile::tempdir()?;
            let old = tmp.path().join("old");
            std::fs::write(&old, b"old")?;
            std::fs::set_permissions(&old, Permissions::from_mode(0o600))?;
            if !set(&File::open(tmp.path())?, DEFAULT_ACL, &acl())? {
                return Ok(());
            }
            let like = File::open(&old)?;
            let file = staged(tmp.path(), Some(&like))?;
            let kept = Attributes::of(&file)?;
            assert!(!kept.extended.contains_key(OsStr::new(ACCESS_ACL)));
            assert!(kept == Attributes::of(&like)?);
            Ok(())
        }

        #[test]
        fn a_privileged_file_is_never_replaced() -> TestResult {
            let tmp = tempfile::tempdir()?;
            let old = tmp.path().join("old");
            std::fs::write(&old, b"old")?;
            for bits in [0o4755, 0o2755] {
                std::fs::set_permissions(&old, Permissions::from_mode(bits))?;
                let like = File::open(&old)?;
                assert!(matches!(
                    stage(tmp.path(), Some(&like)),
                    Err(StageError::Attributes)
                ));
                assert_eq!(dir_names(tmp.path())?, vec![OsString::from("old")]);
            }
            Ok(())
        }

        #[test]
        fn a_new_file_gets_the_usual_mode() -> TestResult {
            let tmp = tempfile::tempdir()?;
            let usual = tmp.path().join("usual");
            std::fs::write(&usual, b"x")?;
            staged(tmp.path(), None)?;
            assert_eq!(mode(&tmp.path().join(".new"))?, mode(&usual)?);
            Ok(())
        }

        #[test]
        fn a_failed_or_refused_stage_leaves_nothing_of_its_own() -> TestResult {
            let tmp = tempfile::tempdir()?;
            let dir = crate::open_dir_nofollow(tmp.path())?;
            let failed = stage_file_at(dir.as_fd(), OsStr::new(".new"), None, |file| {
                file.write_all(b"half")?;
                Err(io::Error::from(Errno::NOSPC))
            });
            let Err(StageError::Io(error)) = failed else {
                return Err(TestError::Unexpected("I/O error expected".into()));
            };
            assert_eq!(Errno::from_io_error(&error), Some(Errno::NOSPC));
            assert!(dir_names(tmp.path())?.is_empty());

            // An existing entry is neither used nor removed, also a link.
            symlink("missing", tmp.path().join(".new"))?;
            assert!(matches!(stage(tmp.path(), None), Err(StageError::Io(_))));
            assert!(tmp.path().join(".new").is_symlink());
            assert!(!tmp.path().join("missing").exists());
            for name in ["", ".", "..", "a/b"] {
                assert!(stage_file_at(dir.as_fd(), OsStr::new(name), None, |_| Ok(())).is_err());
            }
            Ok(())
        }

        #[test]
        fn a_name_taken_over_by_somebody_else_is_not_removed() -> TestResult {
            let tmp = tempfile::tempdir()?;
            let dir = crate::open_dir_nofollow(tmp.path())?;
            let path = tmp.path().join(".new");
            let result = stage_file_at(dir.as_fd(), OsStr::new(".new"), None, |file| {
                file.write_all(b"mine")?;
                // The first file still exists, so its inode is not used again.
                std::fs::rename(&path, tmp.path().join("aside"))?;
                std::fs::write(&path, b"foreign")
            });
            assert!(matches!(result, Err(StageError::Io(_))));
            assert_eq!(std::fs::read(&path)?, b"foreign");
            Ok(())
        }
    }
}
