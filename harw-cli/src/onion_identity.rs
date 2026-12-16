//! Dauerhafte Onion-Identität: automatische Sicherung, Wiederherstellung und bewusste Rotation.
//!
//! Der Schlüssel der Onion-Adresse liegt im arti-Keystore unter `<onion_dir>/state`. Er wird bei jedem
//! Start des Onion-Dienstes gesichert (neben `<onion_dir>`, nicht darin) und beim Start zurückgespielt,
//! falls der Zustandsordner fehlt. Nur `harw admin onion-rotate --yes` ändert die Adresse absichtlich.

#[cfg(target_os = "linux")]
pub(crate) mod publication_fence;

use std::fs;
use std::path::{Path, PathBuf};

const NICKNAME: &str = "harw-session";
const KEY_FILE: &str = "ks_hs_id.ed25519_expanded_private";

fn key_path(onion_dir: &Path) -> PathBuf {
    onion_dir.join("state").join("keystore").join("hss").join(NICKNAME).join(KEY_FILE)
}

/// Sicherungsordner neben dem Onion-Ordner: `<onion_dir>.identity-backup`.
pub(crate) fn backup_dir(onion_dir: &Path) -> PathBuf {
    let mut name = onion_dir.file_name().map_or_else(|| "onion".into(), std::ffi::OsString::from);
    name.push(".identity-backup");
    onion_dir.with_file_name(name)
}

#[cfg(unix)]
fn private_mode(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| format!("{}: {e}", path.display()))
}
#[cfg(not(unix))]
fn private_mode(_: &Path, _: u32) -> Result<(), String> {
    Ok(())
}

fn private_dirs(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
    private_mode(path, 0o700)
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    harw_fsutil::write_atomic(path, bytes, harw_fsutil::AtomicWriteOptions::private())
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    private_mode(&tmp, 0o600)?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Spielt den gesicherten Schlüssel zurück, wenn er im Keystore fehlt. `Ok(true)` = wiederhergestellt.
pub(crate) fn restore_if_missing(onion_dir: &Path) -> Result<bool, String> {
    let live = key_path(onion_dir);
    let saved = backup_dir(onion_dir).join(KEY_FILE);
    if live.exists() || !saved.is_file() {
        return Ok(false);
    }
    let bytes = fs::read(&saved).map_err(|e| format!("{}: {e}", saved.display()))?;
    if let Some(parent) = live.parent() {
        let mut dir = onion_dir.to_path_buf();
        for part in parent.strip_prefix(onion_dir).map_err(|e| e.to_string())?.components() {
            dir.push(part);
            private_dirs(&dir)?;
        }
    }
    write_private(&live, &bytes)?;
    Ok(true)
}

/// Reads the persisted locator before launching Arti. Once a locator is
/// recorded, Arti must never generate a replacement key on ordinary startup.
#[cfg(feature = "onion")]
pub(crate) fn expected_locator(
    onion_dir: &Path,
) -> Result<Option<harw_onion::OnionLocator>, String> {
    let mut expected = None;
    for path in [onion_dir.join("locator"), backup_dir(onion_dir).join("locator")] {
        let locator = match fs::read_to_string(&path) {
            Ok(text) => text.trim().parse::<harw_onion::OnionLocator>().map_err(|error| {
                format!("invalid stored Onion locator at {}: {error}", path.display())
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        if expected.as_ref().is_some_and(|previous| previous != &locator) {
            return Err("live and backup Onion locators disagree".to_owned());
        }
        expected = Some(locator);
    }
    if expected.is_some() && !key_path(onion_dir).is_file() {
        return Err("the recorded Onion identity has no usable private key".to_owned());
    }
    Ok(expected)
}

/// Sichert den aktuellen Schlüssel, wenn er sich von der Sicherung unterscheidet. `Ok(true)` = geschrieben.
pub(crate) fn backup_now(onion_dir: &Path) -> Result<bool, String> {
    let live = key_path(onion_dir);
    let Ok(bytes) = fs::read(&live) else { return Ok(false) };
    let dir = backup_dir(onion_dir);
    let saved = dir.join(KEY_FILE);
    if fs::read(&saved).is_ok_and(|old| old == bytes) {
        return Ok(false);
    }
    private_dirs(&dir)?;
    write_private(&saved, &bytes)?;
    if let Ok(locator) = fs::read(onion_dir.join("locator")) {
        write_private(&dir.join("locator"), &locator)?;
    }
    Ok(true)
}

/// Rotation: legt Schlüssel und Keystore-Ordner beiseite (`retired/<unix>`), löscht die aktuelle Sicherung
/// und die Adressdatei. Beim nächsten Start des Gateways entsteht eine neue Adresse.
pub(crate) fn rotate(onion_dir: &Path) -> Result<PathBuf, String> {
    let dir = backup_dir(onion_dir);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let retired = dir.join("retired").join(stamp.to_string());
    private_dirs(&retired)?;
    let keystore = onion_dir.join("state").join("keystore").join("hss").join(NICKNAME);
    if keystore.exists() {
        fs::rename(&keystore, retired.join("keystore")).map_err(|e| format!("{}: {e}", keystore.display()))?;
    }
    let hss = onion_dir.join("state").join("hss").join(NICKNAME);
    if hss.exists() {
        fs::rename(&hss, retired.join("hss")).map_err(|e| format!("{}: {e}", hss.display()))?;
    }
    for name in [KEY_FILE, "locator"] {
        let _ = fs::remove_file(dir.join(name));
    }
    let _ = fs::remove_file(onion_dir.join("locator"));
    Ok(retired)
}

/// Identity custody for the managed Workspace. The caller holds the Workspace
/// publisher lock across provisioning, verification and publication.
#[cfg(all(unix, feature = "onion-agent-tools"))]
pub(crate) mod workspace {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::fd::AsFd as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    use harw_fsutil::{
        AtomicWriteOptions, AtomicWriteOutcome, OpenMode, atomic::write_atomic_at_checked,
        ensure_owned_directory, ensure_private_regular, entry_type_at, mkdir_at, open_beneath,
        open_dir_at, open_dir_nofollow, read_dir_names, same_file_at,
    };
    use harw_onion::{OnionLocator, OnionServer, OnionServerConfig};
    use zeroize::Zeroizing;

    use super::{KEY_FILE, backup_dir};

    pub(crate) const NICKNAME: &str = "harw-workspace";
    const DIRECTORY: &str = "r18-workspace-onion";
    const RECORD: &str = "harw-workspace.v1";
    const MAX_KEY: usize = 8192;
    const INVALID: &str = "incompatible or unsafe Workspace Onion identity";

    fn invalid() -> io::Error {
        io::Error::other(INVALID)
    }

    fn require(valid: bool) -> io::Result<()> {
        if valid { Ok(()) } else { Err(invalid()) }
    }

    fn child(parent: &File, name: &Path, create: bool) -> io::Result<Option<File>> {
        if create && mkdir_at(parent.as_fd(), name, 0o700)? {
            parent.sync_all()?;
        }
        let dir = match open_dir_at(parent.as_fd(), name) {
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        ensure_owned_directory(&dir)?;
        require(dir.metadata()?.mode() & 0o077 == 0)?;
        Ok(Some(dir))
    }

    fn key_directory(root: &File, create: bool) -> io::Result<Option<File>> {
        let mut current = root.try_clone()?;
        for part in ["state", "keystore", "hss", NICKNAME] {
            if part == NICKNAME {
                require(read_dir_names(current.as_fd())?.iter().all(|n| n.as_os_str() == OsStr::new(NICKNAME)))?;
            }
            let Some(next) = child(&current, Path::new(part), create)? else { return Ok(None) };
            if part == "state" && let Some(runtime) = child(&next, Path::new("hss"), false)? {
                require(entry_type_at(runtime.as_fd(), Path::new(super::NICKNAME))?.is_none())?;
                let _slot = child(&runtime, Path::new(NICKNAME), false)?;
            }
            current = next;
        }
        Ok(Some(current))
    }

    fn read(dir: &File, name: &str, max: usize) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        let path = Path::new(name);
        let file = match open_beneath(dir.as_fd(), path, OpenMode::read_only()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        ensure_private_regular(&file)?;
        let before = file.metadata()?;
        require(before.nlink() == 1 && (1..=max as u64).contains(&before.len()))?;
        let mut bytes = Zeroizing::new(Vec::with_capacity(max + 1));
        (&file).take(max as u64 + 1).read_to_end(&mut bytes)?;
        let after = file.metadata()?;
        require(after.nlink() == 1 && bytes.len() as u64 == before.len() && before.len() == after.len()
            && before.ctime() == after.ctime() && before.ctime_nsec() == after.ctime_nsec()
            && same_file_at(dir.as_fd(), path, &file)?)?;
        Ok(Some(bytes))
    }

    fn write_new(dir: &File, name: &str, bytes: &[u8]) -> io::Result<()> {
        let outcome = write_atomic_at_checked(
            dir.as_fd(), OsStr::new(name), bytes, AtomicWriteOptions::private(),
            || require(entry_type_at(dir.as_fd(), Path::new(name))?.is_none()),
        )?;
        require(matches!(outcome, AtomicWriteOutcome::Committed))
    }

    fn parse_locator(bytes: &[u8]) -> io::Result<OnionLocator> {
        std::str::from_utf8(bytes).map_err(|_| invalid())?.trim().parse().map_err(|_| invalid())
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Operation { Restore, Inspect, Backup }

    fn check(path: &Path, op: Operation) -> io::Result<(bool, Option<OnionLocator>)> {
        require(path.file_name() == Some(OsStr::new(DIRECTORY)))?;
        let anchor = open_dir_nofollow(Path::new("/"))?;
        let relative = path.parent().ok_or_else(invalid)?.strip_prefix("/").map_err(|_| invalid())?;
        let parent = open_beneath(anchor.as_fd(), relative, OpenMode::read_only())?;
        ensure_owned_directory(&parent)?;
        let root = child(&parent, Path::new(DIRECTORY), false)?.ok_or_else(invalid)?;
        let _cache = child(&root, Path::new("cache"), false)?;
        let slot = key_directory(&root, false)?;
        let live = slot.as_ref().map(|dir| read(dir, KEY_FILE, MAX_KEY)).transpose()?.flatten();
        let mut locator = read(&root, "locator", 128)?.map(|bytes| parse_locator(&bytes)).transpose()?;
        let sibling = backup_dir(path);
        let name = Path::new(sibling.file_name().ok_or_else(invalid)?);
        let backup = child(&parent, name, false)?;
        let mut changed = false;

        // A single atomic record binds the pin and key. A legacy pair of loose
        // files, an empty backup or a damaged record must never look like first use.
        if let Some(dir) = backup {
            require(read_dir_names(dir.as_fd())?.iter().all(|n| n.as_os_str() == OsStr::new(RECORD)))?;
            let saved = read(&dir, RECORD, MAX_KEY + 160)?.ok_or_else(invalid)?;
            let (digest, body) = saved.split_at_checked(32).ok_or_else(invalid)?;
            require(digest == blake3::hash(body).as_bytes())?;
            let split = body.iter().position(|c| *c == b'\n').ok_or_else(invalid)?;
            let pin = parse_locator(&body[..split])?;
            let key = &body[split + 1..];
            require((1..=MAX_KEY).contains(&key.len()) && locator.as_ref().is_none_or(|value| value == &pin))?;
            locator = Some(pin);
            if let Some(bytes) = live {
                require(bytes.as_slice() == key)?;
            } else {
                require(op == Operation::Restore)?;
                let target = key_directory(&root, true)?.ok_or_else(invalid)?;
                write_new(&target, KEY_FILE, key)?;
                changed = true;
            }
        } else {
            if live.is_none() {
                require(locator.is_none())?;
                if let Some(dir) = slot {
                    require(read_dir_names(dir.as_fd())?.is_empty())?;
                }
            }
            // Recover an interrupted first provisioning only if Arti can load
            // the existing private key under this exact nickname.
            if live.is_some() && op != Operation::Restore {
                let mut config = OnionServerConfig::new(path.join("state"), path.join("cache"));
                config.nickname = NICKNAME.into();
                if let Some(pin) = &locator {
                    config.virtual_port = pin.port();
                }
                let actual = OnionServer::stored_identity(&config).map_err(|_| invalid())?.ok_or_else(invalid)?;
                require(locator.as_ref().is_none_or(|pin| pin == &actual))?;
            }
            if op == Operation::Backup {
                let key = live.ok_or_else(invalid)?;
                let pin = locator.as_ref().ok_or_else(invalid)?;
                let mut saved = Zeroizing::new(Vec::with_capacity(MAX_KEY + 160));
                saved.resize(32, 0);
                saved.extend_from_slice(format!("{pin}\n").as_bytes());
                saved.extend_from_slice(&key);
                let digest = blake3::hash(&saved[32..]);
                saved[..32].copy_from_slice(digest.as_bytes());
                let target = child(&parent, name, true)?.ok_or_else(invalid)?;
                write_new(&target, RECORD, &saved)?;
                changed = true;
            }
        }
        Ok((changed, locator))
    }

    pub(crate) fn restore_if_missing(path: &Path) -> Result<bool, String> {
        check(path, Operation::Restore).map(|result| result.0).map_err(|_| INVALID.into())
    }

    pub(crate) fn expected_locator(path: &Path) -> Result<Option<OnionLocator>, String> {
        check(path, Operation::Inspect).map(|result| result.1).map_err(|_| INVALID.into())
    }

    pub(crate) fn backup_now(path: &Path) -> Result<bool, String> {
        check(path, Operation::Backup).map(|result| result.0).map_err(|_| INVALID.into())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;
        use std::os::unix::fs::symlink;
        use std::path::PathBuf;

        type TestResult = Result<(), Box<dyn std::error::Error>>;

        fn setup(parent: &Path) -> io::Result<PathBuf> {
            let path = parent.canonicalize()?.join(DIRECTORY);
            for dir in [path.clone(), path.join("state"), path.join("cache")] {
                super::super::private_dirs(&dir).map_err(io::Error::other)?;
            }
            Ok(path)
        }

        fn key(path: &Path) -> PathBuf {
            path.join("state/keystore/hss").join(NICKNAME).join(KEY_FILE)
        }

        #[test]
        fn workspace_round_trip_keeps_the_arti_pin_and_ignores_the_legacy_backup() -> TestResult {
            let tmp = tempfile::tempdir()?;
            let dir = setup(tmp.path())?;
            let legacy = tmp.path().join("r18-agent-tools-onion");
            let old = backup_dir(&legacy).join(KEY_FILE);
            super::super::private_dirs(&backup_dir(&legacy))?;
            super::super::write_private(&old, b"legacy")?;
            assert!(restore_if_missing(&legacy).is_err());
            assert!(!restore_if_missing(&dir)?);
            assert!(expected_locator(&dir)?.is_none());
            assert!(!key(&dir).exists());

            let mut config = OnionServerConfig::new(dir.join("state"), dir.join("cache"));
            config.nickname = NICKNAME.into();
            let pin = OnionServer::provision_identity(&config)?;
            assert!(expected_locator(&dir)?.is_none());
            super::super::write_private(&dir.join("locator"), format!("{pin}\n").as_bytes())?;
            assert!(backup_now(&dir)?);
            assert!(!backup_now(&dir)?);
            fs::remove_dir_all(dir.join("state"))?;
            let wrong = OnionLocator::new(pin.host(), if pin.port() == 443 { 80 } else { 443 })?;
            super::super::write_private(&dir.join("locator"), wrong.to_string().as_bytes())?;
            assert!(restore_if_missing(&dir).is_err());
            assert!(!key(&dir).exists());
            fs::remove_file(dir.join("locator"))?;
            assert!(expected_locator(&dir).is_err());
            assert!(restore_if_missing(&dir)?);
            assert!(!restore_if_missing(&dir)?);
            assert_eq!(expected_locator(&dir)?.as_ref(), Some(&pin));
            assert_eq!(OnionServer::stored_identity(&config)?, Some(pin));
            assert!(!super::super::key_path(&dir).exists());
            assert_eq!(fs::read(old)?, b"legacy");

            fs::remove_file(key(&dir))?;
            super::super::write_private(&backup_dir(&dir).join(RECORD), b"damaged")?;
            assert!(restore_if_missing(&dir).is_err());
            assert!(!key(&dir).exists());
            Ok(())
        }

        #[test]
        fn workspace_rejects_foreign_slots_and_aliased_stores_before_writing() -> TestResult {
            let tmp = tempfile::tempdir()?;
            let dir = setup(tmp.path())?;
            let root = File::from(open_dir_nofollow(&dir)?);
            let fresh = key_directory(&root, true)?.ok_or("missing slot")?;
            write_new(&fresh, "foreign-key", b"unrecognized")?;
            assert!(expected_locator(&dir).is_err());
            fs::remove_file(key(&dir).with_file_name("foreign-key"))?;
            assert!(expected_locator(&dir)?.is_none());
            let old = super::super::key_path(&dir);
            super::super::private_dirs(old.parent().ok_or("no parent")?)?;
            assert!(restore_if_missing(&dir).is_err());
            assert!(expected_locator(&dir).is_err());
            fs::remove_dir_all(dir.join("state/keystore"))?;
            let other = tmp.path().join("other");
            super::super::private_dirs(&other)?;
            symlink(&other, dir.join("state/keystore"))?;
            assert!(restore_if_missing(&dir).is_err());
            fs::remove_file(dir.join("state/keystore"))?;
            symlink(&other, backup_dir(&dir))?;
            assert!(backup_now(&dir).is_err());
            assert!(expected_locator(&dir).is_err());
            fs::remove_file(backup_dir(&dir))?;
            symlink(other.join("missing"), dir.join("locator"))?;
            assert!(restore_if_missing(&dir).is_err());
            fs::remove_file(dir.join("locator"))?;
            let target = key(&dir);
            let _slot = key_directory(&root, true)?.ok_or("missing slot")?;
            super::super::write_private(&target, b"linked")?;
            assert!(expected_locator(&dir).is_err());
            fs::hard_link(&target, other.join("alias"))?;
            assert!(restore_if_missing(&dir).is_err());
            assert!(!backup_dir(&dir).exists());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded(root: &Path) -> PathBuf {
        let onion = root.join("onion");
        let key = key_path(&onion);
        fs::create_dir_all(key.parent().unwrap()).unwrap();
        fs::write(&key, b"secret").unwrap();
        fs::write(onion.join("locator"), b"x.onion:443\n").unwrap();
        onion
    }

    #[test]
    fn backup_restore_and_rotate() {
        let tmp = tempfile::tempdir().unwrap();
        let onion = seeded(tmp.path());
        assert!(backup_now(&onion).unwrap());
        assert!(!backup_now(&onion).unwrap(), "unchanged key is not rewritten");
        fs::remove_dir_all(onion.join("state")).unwrap();
        assert!(restore_if_missing(&onion).unwrap());
        assert_eq!(fs::read(key_path(&onion)).unwrap(), b"secret");
        let retired = rotate(&onion).unwrap();
        assert!(retired.join("keystore").exists());
        assert!(!key_path(&onion).exists());
        assert!(!restore_if_missing(&onion).unwrap(), "rotation drops the backup");
    }

    #[cfg(feature = "onion")]
    #[test]
    fn recorded_locator_requires_a_restored_key() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let onion = seeded(tmp.path());
        let text = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";
        fs::write(onion.join("locator"), text)?;
        assert!(backup_now(&onion)?);
        fs::remove_file(key_path(&onion))?;
        assert!(expected_locator(&onion).is_err());
        assert!(restore_if_missing(&onion)?);
        assert_eq!(expected_locator(&onion)?, Some(text.parse()?));
        Ok(())
    }
}
