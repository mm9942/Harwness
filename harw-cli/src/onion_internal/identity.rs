//! Fixed Internal operations always run under the same lock as publication.

use super::*;
use crate::{
    cli::InternalOnionIdentityOperation as Operation,
    onion_identity::sealed::{self, Authority, Custody, Pin},
};

const SEALED: &str = "identity.backup.v3";
const INVALID: &str = "internal Onion identity, backup or authority does not match";
const MIGRATE: &str =
    "internal Onion backup requires explicit migration with its original live key";

impl IdentityRecord {
    fn pin(&self) -> Result<Pin, String> {
        self.locator()?;
        Ok(Pin {
            generation: self.locator_generation,
            locator: self.locator.clone(),
            key_digest: self.key_digest.clone(),
        })
    }
}

struct Service<'a> {
    home: &'a Path,
    settings: &'a Settings,
    dir: &'a File,
    authority: &'a Authority,
}

impl Service<'_> {
    fn custody(&self, initialize: bool) -> Result<Custody, String> {
        let path = &self.settings.directory;
        Custody::open(
            self.home,
            path,
            path,
            ("internal", &self.settings.service_id, NICKNAME),
            self.authority,
            initialize,
        )
    }

    fn legacy(&self) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
        sealed::read(self.dir, BACKUP_FILE, MAX_KEY)
    }

    fn current(&self, record: &IdentityRecord) -> Result<Custody, String> {
        if self.legacy()?.is_some() {
            return Err(MIGRATE.into());
        }
        let custody = self.custody(false)?;
        if custody.current()? != record.pin()? {
            return Err(INVALID.into());
        }
        Ok(custody)
    }

    fn provision(&self) -> Result<(), String> {
        // A missing record cannot convert an existing live or saved key into
        // a brand new trust decision. Recovery requires the original record.
        if self.legacy()?.is_some()
            || sealed::read(self.dir, RECORD_FILE, 4096)?.is_some()
            || sealed::read(self.dir, SEALED, 65536)?.is_some()
            || sealed::read(self.dir, KEY_FILE, MAX_KEY)?.is_some()
        {
            return Err("internal Onion storage already contains an identity".into());
        }
        let path = &self.settings.directory;
        for name in ["state", "cache"] {
            sealed::child(self.dir, Path::new(name), true)?;
        }
        let custody = self.custody(true)?;
        if !custody.fresh {
            return Err("internal Onion custody already exists".into());
        }
        let config = server_config(path);
        let locator = OnionServer::provision_identity(&config).map_err(|_| INVALID)?;
        let key = secret_key(self.dir, KEY_FILE)?;
        let record = IdentityRecord {
            version: 1,
            locator: locator.to_string(),
            locator_generation: LocatorGeneration::FIRST.get(),
            key_digest: blake3::hash(&key).to_hex().to_string(),
        };
        verify_identity(path, self.dir, &record)?;
        let pin = record.pin()?;
        custody.record(&pin)?;
        let encoded = toml::to_string(&record).map_err(|_| INVALID)?;
        sealed::write(self.dir, RECORD_FILE, encoded.as_bytes())?;
        custody.backup(self.dir, SEALED, &pin, &key)?;
        println!("{locator}");
        Ok(())
    }

    fn migrate(&self, record: &IdentityRecord) -> Result<(), String> {
        let key = self.legacy()?.ok_or(MIGRATE)?;
        let pin = record.pin()?;
        if pin.generation != LocatorGeneration::FIRST.get()
            || !record.matches_key(&key)
            || secret_key(self.dir, KEY_FILE)?.as_slice() != key.as_slice()
        {
            return Err(INVALID.into());
        }
        verify_identity(&self.settings.directory, self.dir, record)?;
        let sealed = sealed::read(self.dir, SEALED, 65536)?.is_some();
        let custody = self.custody(!sealed)?;
        if custody.fresh {
            custody.record(&pin)?;
        } else if custody.current()? != pin {
            return Err(INVALID.into());
        }
        if sealed {
            let _key = custody.restore(self.dir, SEALED, &pin)?;
        } else {
            custody.backup(self.dir, SEALED, &pin, &key)?;
        }
        sealed::remove_matching(self.dir, BACKUP_FILE, &key)
    }

    fn backup(&self, record: &IdentityRecord) -> Result<(), String> {
        let custody = self.current(record)?;
        verify_identity(&self.settings.directory, self.dir, record)?;
        let pin = record.pin()?;
        if sealed::read(self.dir, SEALED, 65536)?.is_some() {
            let _existing = custody.restore(self.dir, SEALED, &pin)?;
        }
        let key = secret_key(self.dir, KEY_FILE)?;
        custody.backup(self.dir, SEALED, &pin, &key)
    }

    fn restore(&self, record: &IdentityRecord) -> Result<(), String> {
        let custody = self.current(record)?;
        let saved = custody.restore(self.dir, SEALED, &record.pin()?)?;
        if let Some(key) = sealed::read(self.dir, KEY_FILE, MAX_KEY)? {
            if key.as_slice() != saved.as_slice() {
                return Err("refusing to replace a different live internal Onion key".into());
            }
        } else {
            sealed::child(self.dir, Path::new("cache"), true)?;
            let mut slot = self.dir.try_clone().map_err(|_| INVALID)?;
            for name in ["state", "keystore", "hss", NICKNAME] {
                slot = sealed::child(&slot, Path::new(name), true)?;
            }
            if sealed::read(&slot, crate::onion_identity::KEY_FILE, MAX_KEY)?.is_some() {
                return Err(INVALID.into());
            }
            sealed::write(&slot, crate::onion_identity::KEY_FILE, &saved)?;
        }
        verify_identity(&self.settings.directory, self.dir, record)?;
        Ok(())
    }
}

pub(super) fn check_publication(
    home: &Path,
    settings: &Settings,
    dir: &File,
    record: &IdentityRecord,
    public_key: &[u8],
) -> Result<(), String> {
    let authority = Authority::new(&settings.node_id, public_key)?;
    let service = Service {
        home,
        settings,
        dir,
        authority: &authority,
    };
    let saved = service
        .current(record)?
        .restore(dir, SEALED, &record.pin()?)?;
    if saved.as_slice() != secret_key(dir, KEY_FILE)?.as_slice() {
        return Err(INVALID.into());
    }
    Ok(())
}

pub(crate) fn identity(
    home: &Path,
    config: &harw_config::ResolvedConfig,
    file: &Path,
    client_directory: &Path,
    operation: Operation,
) -> Result<(), String> {
    let settings = Settings::read(file)?;
    let authority = Authority::resolve(
        config,
        AuthHubNodeSigner::service_key_namespace(),
        &settings.node_id,
    )?;
    let path = &settings.directory;
    for client in [
        client_directory.to_owned(),
        crate::onion_identity::backup_dir(client_directory),
    ] {
        let client = client.canonicalize().unwrap_or(client);
        if path.starts_with(&client) || client.starts_with(path) {
            return Err("client and internal Onion directories overlap".into());
        }
    }
    if operation == Operation::Provision {
        let parent = sealed::directory(path.parent().ok_or(INVALID)?)?;
        sealed::child(&parent, Path::new(path.file_name().ok_or(INVALID)?), true)?;
    }
    let dir = sealed::directory(path)?;
    let _lock = identity_lock(&dir)?;
    let service = Service {
        home,
        settings: &settings,
        dir: &dir,
        authority: &authority,
    };
    match operation {
        Operation::Provision => service.provision(),
        Operation::Backup => service.backup(&read_record(&dir)?),
        Operation::Restore => service.restore(&read_record(&dir)?),
        Operation::Migrate => service.migrate(&read_record(&dir)?),
    }
}

#[cfg(test)]
mod tests;
