//! Fixed Client and legacy standalone tools. Managed rollover publishers
//! retain their own signed journal and never enter this adapter.

use std::{
    fs::File,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use harw_fsutil::{
    OpenMode, ensure_private_regular, entry_type_at, open_beneath, read_dir_names, rename_at,
    same_file_at,
};
use harw_onion::{OnionLocator, OnionServer, OnionServerConfig, rotation::LocatorGeneration};
use zeroize::Zeroizing;

use super::{
    KEY_FILE, NICKNAME, backup_dir,
    sealed::{Authority, Custody, MAX_KEY, Pin, child, directory, read, remove_matching, write},
};

pub(crate) const SEALED: &str = "identity.v3";
const LOCATOR: &str = "locator";
const LOCK: &str = "identity.lock";
const INVALID: &str = "fixed Onion identity, backup or locator changed";
const MIGRATE: &str =
    "legacy Onion backup requires explicit migration with the original live identity";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Startup,
    Provision,
    Existing,
    Backup,
    Restore,
    Migrate,
}

#[derive(Clone, Copy)]
pub(crate) enum Service {
    Client,
    #[cfg(feature = "onion-agent-tools")]
    Agent,
}

impl Service {
    fn binding(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Client => (
                "client",
                harw_protocol::channel::CLIENT_ONION_SERVICE,
                NICKNAME,
            ),
            #[cfg(feature = "onion-agent-tools")]
            Self::Agent => ("legacy-agent", super::workspace::NICKNAME, NICKNAME),
        }
    }
}

pub(crate) struct Prepared {
    pub(crate) config: OnionServerConfig,
    pub(crate) generation: LocatorGeneration,
    _lock: File,
}

impl Prepared {
    pub(crate) fn require_locator(&self, locator: &OnionLocator) -> Result<(), String> {
        if self.config.expected_locator.as_ref() != Some(locator) {
            return Err(INVALID.into());
        }
        Ok(())
    }
}

struct Store {
    live: File,
    backup: File,
    config: OnionServerConfig,
    lock: File,
}

impl Store {
    fn open(path: &Path, create: bool) -> Result<Self, String> {
        let saved = backup_dir(path);
        let parent = directory(path.parent().ok_or(INVALID)?)?;
        let live = child(&parent, Path::new(path.file_name().ok_or(INVALID)?), create)?;
        let name = Path::new(LOCK);
        let lock = open_beneath(
            live.as_fd(),
            name,
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )
        .map_err(|_| INVALID)?;
        ensure_private_regular(&lock).map_err(|_| INVALID)?;
        lock.try_lock()
            .map_err(|_| "fixed Onion identity is in use")?;
        if lock.metadata().map_err(|_| INVALID)?.nlink() != 1
            || !same_file_at(live.as_fd(), name, &lock).map_err(|_| INVALID)?
        {
            return Err(INVALID.into());
        }
        let backup = child(
            &parent,
            Path::new(saved.file_name().ok_or(INVALID)?),
            create,
        )?;
        for dir in ["state", "cache"] {
            child(&live, Path::new(dir), create)?;
        }
        let config = OnionServerConfig::new(path.join("state"), path.join("cache"));
        Ok(Self {
            live,
            backup,
            config,
            lock,
        })
    }

    fn key(&self) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
        let relative = format!("state/keystore/hss/{NICKNAME}/{KEY_FILE}");
        read(&self.live, &relative, MAX_KEY)
    }

    fn restore(&self, key: &[u8]) -> Result<(), String> {
        let mut current = self.live.try_clone().map_err(|_| INVALID)?;
        for name in ["state", "keystore", "hss", NICKNAME] {
            current = child(&current, Path::new(name), true)?;
        }
        if read(&current, KEY_FILE, MAX_KEY)?.is_some() {
            return Err(INVALID.into());
        }
        write(&current, KEY_FILE, key)
    }

    fn locator(dir: &File) -> Result<Option<OnionLocator>, String> {
        read(dir, LOCATOR, 128)?
            .map(|bytes| {
                let text = std::str::from_utf8(&bytes).map_err(|_| INVALID)?;
                let raw = text.strip_suffix('\n').unwrap_or(text);
                let locator: OnionLocator = raw.parse().map_err(|_| INVALID)?;
                if locator.to_string() != raw {
                    return Err(INVALID.into());
                }
                Ok(locator)
            })
            .transpose()
    }

    fn check_locators(&self, pin: &Pin) -> Result<OnionLocator, String> {
        let expected = pin.locator()?;
        for dir in [&self.live, &self.backup] {
            if Self::locator(dir)?
                .as_ref()
                .is_some_and(|locator| *locator != expected)
            {
                return Err(INVALID.into());
            }
        }
        Ok(expected)
    }

    fn verify(&mut self, pin: &Pin, key: &[u8]) -> Result<(), String> {
        pin.check(key)?;
        let locator = self.check_locators(pin)?;
        self.config.virtual_port = locator.port();
        self.config.expected_locator = Some(locator);
        if self.key()?.as_deref().map(Vec::as_slice) != Some(key)
            || OnionServer::stored_identity(&self.config).map_err(|_| INVALID)?
                != self.config.expected_locator
        {
            return Err(INVALID.into());
        }
        Ok(())
    }

    fn repair_locators(&self, pin: &Pin) -> Result<(), String> {
        self.check_locators(pin)?;
        for dir in [&self.live, &self.backup] {
            if Self::locator(dir)?.is_none() {
                write(dir, LOCATOR, format!("{}\n", pin.locator).as_bytes())?;
            }
        }
        Ok(())
    }

    fn empty(&self) -> Result<bool, String> {
        Ok(self.key()?.is_none()
            && Self::locator(&self.live)?.is_none()
            && Self::locator(&self.backup)?.is_none()
            && read(&self.backup, SEALED, 65536)?.is_none()
            && read(&self.backup, KEY_FILE, MAX_KEY)?.is_none())
    }

    fn provision(
        &mut self,
        custody: &Custody,
        generation: LocatorGeneration,
    ) -> Result<Pin, String> {
        if !self.empty()? {
            return Err(INVALID.into());
        }
        let locator = OnionServer::provision_identity(&self.config).map_err(|_| INVALID)?;
        let key = self.key()?.ok_or(INVALID)?;
        let pin = Pin::new(generation, &locator, &key);
        self.verify(&pin, &key)?;
        custody.record(&pin)?;
        custody.backup(&self.backup, SEALED, &pin, &key)?;
        Ok(pin)
    }

    fn migrate(
        &mut self,
        home: &Path,
        path: &Path,
        authority: &Authority,
        service: Service,
    ) -> Result<Pin, String> {
        let legacy = read(&self.backup, KEY_FILE, MAX_KEY)?.ok_or(MIGRATE)?;
        let locator = Self::locator(&self.live)?.ok_or(MIGRATE)?;
        let pin = Pin::new(LocatorGeneration::FIRST, &locator, &legacy);
        self.verify(&pin, &legacy)?;
        let exists = read(&self.backup, SEALED, 65536)?.is_some();
        let custody = Custody::open(
            home,
            path,
            &backup_dir(path),
            service.binding(),
            authority,
            !exists,
        )?;
        if custody.fresh {
            custody.record(&pin)?;
        } else if custody.current()? != pin {
            return Err(INVALID.into());
        }
        if exists {
            let _key = custody.restore(&self.backup, SEALED, &pin)?;
        } else {
            custody.backup(&self.backup, SEALED, &pin, &legacy)?;
        }
        self.repair_locators(&pin)?;
        // No deletion until exact readback and both durable pins exist.
        remove_matching(&self.backup, KEY_FILE, &legacy)?;
        Ok(pin)
    }

    fn active(&mut self, custody: &Custody, action: Operation) -> Result<Pin, String> {
        let (pin, retired) = custody.last()?;
        if retired {
            if action != Operation::Startup || !self.empty()? {
                return Err("retired Onion identity cannot be restored".into());
            }
            return self.provision(custody, pin.generation()?.next().map_err(|_| INVALID)?);
        }
        self.check_locators(&pin)?;
        let live = self.key()?;
        let encrypted = read(&self.backup, SEALED, 65536)?.is_some();
        if encrypted {
            let saved = custody.restore(&self.backup, SEALED, &pin)?;
            if let Some(key) = &live {
                if key.as_slice() != saved.as_slice() {
                    return Err(INVALID.into());
                }
            } else if matches!(action, Operation::Startup | Operation::Restore) {
                self.restore(&saved)?;
            } else {
                return Err(INVALID.into());
            }
            self.verify(&pin, &saved)?;
        } else if action != Operation::Restore {
            self.verify(&pin, live.as_ref().ok_or(INVALID)?)?;
        } else {
            return Err(INVALID.into());
        }
        if action == Operation::Backup || !encrypted {
            custody.backup(&self.backup, SEALED, &pin, live.as_ref().ok_or(INVALID)?)?;
        }
        Ok(pin)
    }
}

/// All ordinary startup paths run this before creating any publisher. The
/// returned lock must outlive the publisher, including supervisor restarts.
pub(crate) fn prepare(
    home: &Path,
    path: &Path,
    authority: &Authority,
    service: Service,
    action: Operation,
) -> Result<Prepared, String> {
    if action == Operation::Provision && !matches!(service, Service::Client) {
        return Err(INVALID.into());
    }
    let mut store = Store::open(
        path,
        matches!(
            action,
            Operation::Startup | Operation::Provision | Operation::Restore | Operation::Backup
        ),
    )?;
    let pin = if action == Operation::Migrate {
        store.migrate(home, path, authority, service)?
    } else {
        if read(&store.backup, KEY_FILE, MAX_KEY)?.is_some() {
            return Err(MIGRATE.into());
        }
        let initialize = matches!(action, Operation::Startup | Operation::Provision)
            && store.empty()?
            && read_dir_names(store.backup.as_fd())
                .map_err(|_| INVALID)?
                .is_empty();
        if action == Operation::Provision {
            if !initialize
                || read_dir_names(store.live.as_fd())
                    .map_err(|_| INVALID)?
                    .iter()
                    .any(|name| !(name == LOCK || name == "state" || name == "cache"))
            {
                return Err(INVALID.into());
            }
            for name in ["state", "cache"] {
                let dir = child(&store.live, Path::new(name), false)?;
                if !read_dir_names(dir.as_fd()).map_err(|_| INVALID)?.is_empty() {
                    return Err(INVALID.into());
                }
            }
        }
        let custody = Custody::open(
            home,
            path,
            &backup_dir(path),
            service.binding(),
            authority,
            initialize,
        )?;
        if custody.fresh {
            store.provision(&custody, LocatorGeneration::FIRST)?
        } else if action == Operation::Provision {
            return Err(INVALID.into());
        } else {
            store.active(&custody, action)?
        }
    };
    store.repair_locators(&pin)?;
    Ok(Prepared {
        config: store.config,
        generation: pin.generation()?,
        _lock: store.lock,
    })
}

/// The old administrative reset is intentionally separate from continuity
/// rollover. Persist an irreversible retirement marker before removing any
/// pin. A repeated reset resumes a partially completed retirement only.
pub(crate) fn retire(home: &Path, path: &Path, authority: &Authority) -> Result<PathBuf, String> {
    let mut store = Store::open(path, false)?;
    let saved = backup_dir(path);
    let custody = Custody::open(
        home,
        path,
        &saved,
        Service::Client.binding(),
        authority,
        false,
    )?;
    let (pin, retired) = custody.last()?;
    pin.generation()?.next().map_err(|_| INVALID)?;
    store.check_locators(&pin)?;
    if read(&store.backup, KEY_FILE, MAX_KEY)?.is_some() {
        return Err(MIGRATE.into());
    }
    let archive = format!("retired-{}.v3", pin.generation);
    if !retired {
        let live = store.key()?.ok_or(INVALID)?;
        store.verify(&pin, &live)?;
        let _verified = custody.restore(&store.backup, SEALED, &pin)?;
        let sealed = read(&store.backup, SEALED, 65536)?.ok_or(INVALID)?;
        write(&store.backup, &archive, &sealed)?;
        let _archive = custody.restore(&store.backup, &archive, &pin)?;
        custody.retire(&pin)?;
    }
    let archived = read(&store.backup, &archive, 65536)?.ok_or(INVALID)?;
    if let Some(key) = store.key()? {
        pin.check(&key)?;
        let mut slot = store.live.try_clone().map_err(|_| INVALID)?;
        for part in ["state", "keystore", "hss", NICKNAME] {
            slot = child(&slot, Path::new(part), false)?;
        }
        remove_matching(&slot, KEY_FILE, &key)?;
    }
    // Move residual Arti state away from the active nickname. Never archive
    // a raw long-term identity key in the backup directory.
    let state = child(&store.live, Path::new("state"), false)?;
    for prefix in [Some("keystore"), None] {
        let base = match prefix {
            Some(part) => child(&state, Path::new(part), false)?,
            None => state.try_clone().map_err(|_| INVALID)?,
        };
        if entry_type_at(base.as_fd(), Path::new("hss"))
            .map_err(|_| INVALID)?
            .is_none()
        {
            continue;
        }
        let hss = child(&base, Path::new("hss"), false)?;
        if entry_type_at(hss.as_fd(), Path::new(NICKNAME))
            .map_err(|_| INVALID)?
            .is_some()
        {
            let _private = child(&hss, Path::new(NICKNAME), false)?;
            let dest = format!("{NICKNAME}-retired-{}", pin.generation);
            if entry_type_at(hss.as_fd(), Path::new(&dest))
                .map_err(|_| INVALID)?
                .is_some()
            {
                return Err(INVALID.into());
            }
            rename_at(hss.as_fd(), Path::new(NICKNAME), Path::new(&dest)).map_err(|_| INVALID)?;
            hss.sync_all().map_err(|_| INVALID)?;
        }
    }
    if read(&store.backup, SEALED, 65536)?.is_some() {
        remove_matching(&store.backup, SEALED, &archived)?;
    }
    for dir in [&store.live, &store.backup] {
        if let Some(bytes) = read(dir, LOCATOR, 128)? {
            store.check_locators(&pin)?;
            remove_matching(dir, LOCATOR, &bytes)?;
        }
    }
    Ok(saved.join(archive))
}

#[cfg(all(test, feature = "onion-agent-tools"))]
pub(crate) fn recorded(path: &Path) -> Result<Option<OnionLocator>, String> {
    Store::locator(&directory(path)?)
}
