//! Onion custody. Backup transport contains a V3 envelope only.
//! The custodian belongs to this installation and stays outside both the
//! Arti state tree and the backup. Restoring those trees cannot lower its
//! generation. Keeping a separate, current copy of custody is an operator
//! responsibility. This is owner-only disk storage, not a hardware counter.

use std::{
    fs::File,
    io::{self, Read as _, Write as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_config::ResolvedConfig;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, read_dir_names,
    same_file_at, unlink_at, write_atomic_at_with_outcome,
};
use harw_infra_client::KeyRef;
use harw_node_transport::{NodeIdentity, node_key_fingerprint};
use harw_onion::{OnionLocator, rotation::LocatorGeneration};
use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper, SecretId, SecretRecord, envelope};
use harw_types::NodeId;
use secrecy_08::{ExposeSecret as _, SecretBox};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

#[cfg(target_os = "linux")]
pub(crate) mod managed;

const CUSTODY: &str = ".onion-identity-custody";
const KEK: &str = "kek";
const FLOOR: &str = "floor.v3";
const LIMIT: usize = 64 * 1024;
const INVALID: &str = "Onion identity custody, authority or backup does not match";
const STORAGE: &str = "Onion identity storage unavailable or unsafe";
pub(crate) const MAX_KEY: usize = 8192;

#[derive(Serialize)]
pub(crate) struct Authority {
    node: String,
    fingerprint: [u8; 32],
}

impl Authority {
    pub(crate) fn new(node: &NodeId, public: &[u8]) -> Result<Self, String> {
        Ok(Self {
            node: node.as_str().to_owned(),
            fingerprint: node_key_fingerprint(public).ok_or("invalid Onion signing key")?,
        })
    }

    pub(crate) fn client(identity: &NodeIdentity) -> Result<Self, String> {
        Self::new(&identity.node_id, &identity.public_key)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn matches_route(&self, node: &str, fingerprint: [u8; 32]) -> bool {
        self.node == node && self.fingerprint == fingerprint
    }

    /// The local admin process loads exactly the key the publisher would
    /// request. It cannot provide a signing pin in CLI arguments or a backup.
    pub(crate) fn resolve(
        config: &ResolvedConfig,
        namespace: &str,
        node: &NodeId,
    ) -> Result<Self, String> {
        let hub = crate::secret_store::authhub_client(
            config
                .infrastructure
                .as_ref()
                .ok_or("Onion identity requires AuthHub")?,
        )?;
        let key = KeyRef::latest(namespace, node.as_str())
            .map_err(|_| "invalid Onion authority key reference")?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "cannot start local Onion key lookup")?;
        let public = runtime
            .block_on(hub.public_key(&key))
            .map_err(|_| "current Onion authority key unavailable")?
            .into_vec();
        Self::new(node, &public)
    }

    /// The owner policy holds the listener pin that startup has already
    /// compared with AuthHub. It never supplies a new signing key.
    #[cfg(feature = "onion-agent-tools")]
    pub(crate) fn pinned(node: &NodeId, fingerprint: [u8; 32]) -> Self {
        Self {
            node: node.as_str().to_owned(),
            fingerprint,
        }
    }

    #[cfg(feature = "onion-agent-tools")]
    pub(crate) fn matches(&self, pin: &[u8]) -> bool {
        self.fingerprint.as_slice() == pin
    }

    #[cfg(test)]
    pub(crate) fn fixture(value: u8) -> Self {
        Self {
            node: "fixture".into(),
            fingerprint: [value; 32],
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pin {
    pub(crate) generation: u64,
    pub(crate) locator: String,
    pub(crate) key_digest: String,
}

impl Pin {
    pub(crate) fn new(generation: LocatorGeneration, locator: &OnionLocator, key: &[u8]) -> Self {
        Self {
            generation: generation.get(),
            locator: locator.to_string(),
            key_digest: blake3::hash(key).to_hex().to_string(),
        }
    }

    pub(crate) fn locator(&self) -> Result<OnionLocator, String> {
        let locator: OnionLocator = self.locator.parse().map_err(|_| INVALID)?;
        if self.locator != locator.to_string() {
            return Err(INVALID.into());
        }
        Ok(locator)
    }

    pub(crate) fn generation(&self) -> Result<LocatorGeneration, String> {
        LocatorGeneration::new(self.generation).map_err(|_| INVALID.into())
    }

    pub(crate) fn check(&self, key: &[u8]) -> Result<(), String> {
        if key.is_empty()
            || key.len() > MAX_KEY
            || self.key_digest != blake3::hash(key).to_hex().as_str()
        {
            return Err(INVALID.into());
        }
        Ok(())
    }
}

pub(crate) fn directory(path: &Path) -> Result<File, String> {
    let relative = path.strip_prefix("/").map_err(|_| STORAGE)?;
    let root = open_dir_nofollow(Path::new("/")).map_err(|_| STORAGE)?;
    let dir = open_beneath(root.as_fd(), relative, OpenMode::read_only()).map_err(|_| STORAGE)?;
    private(&dir)?;
    Ok(dir)
}

fn private(dir: &File) -> Result<(), String> {
    ensure_owned_directory(dir).map_err(|_| STORAGE)?;
    let meta = dir.metadata().map_err(|_| STORAGE)?;
    if !meta.is_dir() || meta.mode() & 0o077 != 0 {
        return Err(STORAGE.into());
    }
    Ok(())
}

pub(crate) fn child(dir: &File, name: &Path, create: bool) -> Result<File, String> {
    if create && mkdir_at(dir.as_fd(), name, 0o700).map_err(|_| STORAGE)? {
        dir.sync_all().map_err(|_| STORAGE)?;
    }
    let file = open_dir_at(dir.as_fd(), name).map_err(|_| STORAGE)?;
    private(&file)?;
    Ok(file)
}

pub(crate) fn read(
    dir: &File,
    name: &str,
    max: usize,
) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
    let relative = Path::new(name);
    // same_file_at is deliberately restricted to one directory entry.
    // Walk the Arti state/keystore hierarchy with private, pinned parents
    // and check the final basename relative to its immediate parent.
    let mut parent = dir.try_clone().map_err(|_| STORAGE)?;
    for component in relative.parent().ok_or(STORAGE)?.components() {
        let std::path::Component::Normal(entry) = component else {
            return Err(STORAGE.into());
        };
        let child = match open_dir_at(parent.as_fd(), Path::new(entry)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result.map_err(|_| STORAGE)?,
        };
        private(&child)?;
        parent = child;
    }
    let path = Path::new(relative.file_name().ok_or(STORAGE)?);
    let mut file = match open_beneath(parent.as_fd(), path, OpenMode::read_only()) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result.map_err(|_| STORAGE)?,
    };
    ensure_private_regular(&file).map_err(|_| STORAGE)?;
    let before = file.metadata().map_err(|_| STORAGE)?;
    if before.nlink() != 1 || !(1..=max as u64).contains(&before.len()) {
        return Err(STORAGE.into());
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(before.len() as usize + 1));
    (&mut file)
        .take(before.len() + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| STORAGE)?;
    let after = file.metadata().map_err(|_| STORAGE)?;
    if after.nlink() != 1
        || after.len() != before.len()
        || bytes.len() as u64 != after.len()
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || !same_file_at(parent.as_fd(), path, &file).map_err(|_| STORAGE)?
    {
        return Err(STORAGE.into());
    }
    let current = open_beneath(dir.as_fd(), relative, OpenMode::read_only())
        .and_then(|current| current.metadata())
        .map_err(|_| STORAGE)?;
    if (after.dev(), after.ino()) != (current.dev(), current.ino()) {
        return Err(STORAGE.into());
    }
    Ok(Some(bytes))
}

pub(crate) fn write(dir: &File, name: &str, bytes: &[u8]) -> Result<(), String> {
    match write_atomic_at_with_outcome(
        dir.as_fd(),
        name.as_ref(),
        bytes,
        AtomicWriteOptions::private(),
    )
    .map_err(|_| STORAGE)?
    {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(_) => {
            Err("Onion identity directory sync failed".into())
        }
    }
}

pub(crate) fn remove_matching(dir: &File, name: &str, expected: &[u8]) -> Result<(), String> {
    let existing = read(dir, name, LIMIT)?.ok_or(STORAGE)?;
    if existing.as_slice() != expected {
        return Err(INVALID.into());
    }
    unlink_at(dir.as_fd(), Path::new(name)).map_err(|_| STORAGE)?;
    dir.sync_all().map_err(|_| STORAGE.into())
}

/// Created and opened only while the caller owns the service identity lock.
/// The directory selection does not depend on a supplied signing key or
/// service ID. Changing a setting must not select a fresh trust root.
pub(crate) struct Custody {
    root: File,
    scope: [u8; 32],
    pub(crate) fresh: bool,
}

impl Custody {
    pub(crate) fn open(
        home: &Path,
        live: &Path,
        backup: &Path,
        service: (&str, &str, &str),
        authority: &Authority,
        initialize: bool,
    ) -> Result<Self, String> {
        let store = home.join(CUSTODY);
        if [live, backup]
            .into_iter()
            .any(|path| path.starts_with(&store) || store.starts_with(path))
        {
            return Err("Onion key custody overlaps service storage".into());
        }
        let home = directory(home)?;
        let base = child(&home, Path::new(CUSTODY), initialize)?;
        let slot = Self::slot_name(live)?;
        let bytes = serde_json::to_vec(&("harw.fixed-onion.v3", &slot, service, authority))
            .map_err(|_| INVALID)?;
        let custody = Self::open_slot(
            &base,
            Path::new(&slot),
            *blake3::hash(&bytes).as_bytes(),
            initialize,
        )?;
        if !custody.fresh {
            // Even initial provision cannot silently repair lost or changed
            // custody. Existing, incomplete slots need operator recovery.
            let _current = custody.floor()?;
        }
        Ok(custody)
    }

    // The same service path spelled with duplicate separators or "."
    // must never select a second generation floor. Ancestor traversal
    // and symlinks are refused by the pinned directory opens as well.
    fn slot_name(live: &Path) -> Result<String, String> {
        if !live.is_absolute()
            || live
                .components()
                .any(|entry| matches!(entry, std::path::Component::ParentDir))
        {
            return Err(STORAGE.into());
        }
        let canonical: std::path::PathBuf = live.components().collect();
        Ok(blake3::hash(canonical.as_os_str().as_encoded_bytes())
            .to_hex()
            .to_string())
    }

    /// Whether a custody slot was ever created for this service path. Only
    /// a truly absent entry counts as unused. An unsafe or unreadable one is
    /// an error, and nothing is created.
    #[cfg(feature = "onion-agent-tools")]
    pub(crate) fn exists(home: &Path, live: &Path) -> Result<bool, String> {
        let slot = Self::slot_name(live)?;
        let mut current = directory(home)?;
        for name in [CUSTODY, slot.as_str()] {
            let name = Path::new(name);
            if harw_fsutil::entry_type_at(current.as_fd(), name)
                .map_err(|_| STORAGE)?
                .is_none()
            {
                return Ok(false);
            }
            current = child(&current, name, false)?;
        }
        Ok(true)
    }

    fn open_slot(
        base: &File,
        name: &Path,
        scope: [u8; 32],
        initialize: bool,
    ) -> Result<Self, String> {
        let created = initialize && mkdir_at(base.as_fd(), name, 0o700).map_err(|_| STORAGE)?;
        let root = child(base, name, false)?;
        let custody = Self {
            root,
            scope,
            fresh: created,
        };
        if created {
            let mut secret = Zeroizing::new([0u8; 32]);
            getrandom::fill(secret.as_mut()).map_err(|_| STORAGE)?;
            let mut file = open_beneath(
                custody.root.as_fd(),
                Path::new(KEK),
                OpenMode::write_create_new(0o600),
            )
            .map_err(|_| STORAGE)?;
            file.write_all(secret.as_ref()).map_err(|_| STORAGE)?;
            file.sync_all().map_err(|_| STORAGE)?;
            custody.root.sync_all().map_err(|_| STORAGE)?;
            base.sync_all().map_err(|_| STORAGE)?;
        }
        Ok(custody)
    }

    fn wrapper(&self, label: &str, pin: Option<&Pin>) -> Result<LocalHpkeDekWrapper, String> {
        let seed = read(&self.root, KEK, 32)?.ok_or(INVALID)?;
        if seed.len() != 32 {
            return Err(INVALID.into());
        }
        let scope = serde_json::to_vec(&(self.scope, label, pin)).map_err(|_| INVALID)?;
        // The reconstructed V3 wrapper ID is authenticated. Never derive it
        // from the envelope being opened. The library generates a fresh DEK,
        // encapsulation and nonce on each seal, including repeated backups.
        LocalHpkeDekWrapper::new(
            format!("onion-v3/{}", blake3::hash(&scope).to_hex()),
            0,
            CryptoPolicy::default(),
            SecretBox::new(seed.to_vec().into_boxed_slice()),
        )
        .map_err(|_| INVALID.into())
    }

    fn encrypt(&self, label: &str, pin: Option<&Pin>, clear: &[u8]) -> Result<Vec<u8>, String> {
        let wrapper = self.wrapper(label, pin)?;
        let sealed = envelope::seal_v3(&wrapper, &wrapper.policy(), SecretId::new(), clear)
            .map_err(|_| INVALID)?;
        let encoded = serde_json::to_vec(&sealed).map_err(|_| INVALID)?;
        if encoded.len() > LIMIT {
            return Err(INVALID.into());
        }
        Ok(encoded)
    }

    fn decrypt(
        &self,
        label: &str,
        pin: Option<&Pin>,
        bytes: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, String> {
        let sealed: SecretRecord = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
        let wrapper = self.wrapper(label, pin)?;
        let clear = envelope::open_v3(&wrapper, &sealed).map_err(|_| INVALID)?;
        Ok(Zeroizing::new(clear.expose_secret().to_vec()))
    }

    fn load_pin(&self, name: &str) -> Result<Pin, String> {
        let encoded = read(&self.root, name, LIMIT)?.ok_or(INVALID)?;
        let clear = self.decrypt(name, None, &encoded)?;
        let pin: Pin = serde_json::from_slice(&clear).map_err(|_| INVALID)?;
        pin.generation()?;
        pin.locator()?;
        Ok(pin)
    }

    fn floor(&self) -> Result<Pin, String> {
        let floor = self.load_pin(FLOOR)?;
        // A stale copy of the floor cannot roll back an independently
        // retained retirement marker, even with its own authentic envelope.
        let mut high = 0;
        for entry in read_dir_names(self.root.as_fd()).map_err(|_| STORAGE)? {
            let name = entry.to_str().ok_or(STORAGE)?;
            if let Some(raw) = name.strip_prefix("retired-") {
                let generation = raw.parse::<u64>().map_err(|_| STORAGE)?;
                if generation == 0 || raw != generation.to_string() {
                    return Err(INVALID.into());
                }
                high = high.max(generation);
            }
        }
        if high != floor.generation && high != floor.generation - 1 {
            return Err(INVALID.into());
        }
        if high != 0 {
            let retired = self.load_pin(&format!("retired-{high}"))?;
            if retired.generation != high || (high == floor.generation && retired != floor) {
                return Err(INVALID.into());
            }
        }
        Ok(floor)
    }

    fn is_retired(&self, pin: &Pin) -> Result<bool, String> {
        Ok(read(&self.root, &format!("retired-{}", pin.generation), LIMIT)?.is_some())
    }

    pub(crate) fn current(&self) -> Result<Pin, String> {
        let pin = self.floor()?;
        if self.is_retired(&pin)? {
            return Err("Onion identity is retired".into());
        }
        Ok(pin)
    }

    pub(crate) fn last(&self) -> Result<(Pin, bool), String> {
        let pin = self.floor()?;
        let retired = self.is_retired(&pin)?;
        Ok((pin, retired))
    }

    pub(crate) fn record(&self, pin: &Pin) -> Result<(), String> {
        pin.locator()?;
        pin.generation()?;
        if read(&self.root, FLOOR, LIMIT)?.is_some() {
            let (old, retired) = self.last()?;
            if !retired
                || pin.generation != old.generation()?.next().map_err(|_| INVALID)?.get()
                || pin.key_digest == old.key_digest
                || pin.locator == old.locator
            {
                return Err(INVALID.into());
            }
        } else if !self.fresh || pin.generation != 1 {
            return Err(INVALID.into());
        }
        self.write_pin(FLOOR, pin)?;
        if self.current()? != *pin {
            return Err(INVALID.into());
        }
        Ok(())
    }

    fn write_pin(&self, name: &str, pin: &Pin) -> Result<(), String> {
        let clear = serde_json::to_vec(pin).map_err(|_| INVALID)?;
        write(&self.root, name, &self.encrypt(name, None, &clear)?)
    }

    pub(crate) fn retire(&self, pin: &Pin) -> Result<(), String> {
        if self.current()? != *pin {
            return Err(INVALID.into());
        }
        self.write_pin(&format!("retired-{}", pin.generation), pin)?;
        let (last, retired) = self.last()?;
        if !retired || last != *pin {
            return Err(INVALID.into());
        }
        Ok(())
    }

    pub(crate) fn backup(
        &self,
        dir: &File,
        name: &str,
        pin: &Pin,
        key: &[u8],
    ) -> Result<(), String> {
        if self.current()? != *pin {
            return Err(INVALID.into());
        }
        pin.check(key)?;
        let sealed = self.encrypt("arti-key", Some(pin), key)?;
        write(dir, name, &sealed)?;
        if self.restore(dir, name, pin)?.as_slice() != key {
            return Err(INVALID.into());
        }
        Ok(())
    }

    pub(crate) fn restore(
        &self,
        dir: &File,
        name: &str,
        pin: &Pin,
    ) -> Result<Zeroizing<Vec<u8>>, String> {
        if self.current()? != *pin {
            return Err(INVALID.into());
        }
        let bytes = read(dir, name, LIMIT)?.ok_or("encrypted Onion backup unavailable")?;
        let key = self.decrypt("arti-key", Some(pin), &bytes)?;
        pin.check(&key)?;
        Ok(key)
    }
}
