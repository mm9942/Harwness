//! Offline key custody only. Recovery never signs, starts a publisher,
//! advances the journal or reads a storage path from the archive.
use super::*;
use crate::onion_identity::{
    KEY_FILE as ARTI_KEY,
    publication_fence::ClientPublicationFence,
    sealed::{
        self, Pin,
        managed::{self, Record, Vault},
    },
};
use clap::{Args, ValueEnum};
use harw_onion::{OnionServer, OnionServerConfig};

#[cfg(test)]
mod tests;

pub(super) const INVALID: &str =
    "managed Onion identity, inventory, authority or backup does not match";
const STORAGE: &str = "unsafe or unavailable managed Onion storage";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Operation {
    Backup,
    Restore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Plane {
    Client,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct Arguments {
    /// Private Konfigurationsdatei des gestoppten Controllers.
    #[arg(long)]
    config: PathBuf,
    /// Nur für Internal. Dieselbe unabhängige Probe-Konfiguration wie beim Start.
    #[arg(long)]
    internal_probe: Option<PathBuf>,
    #[arg(long)]
    plane: Plane,
    #[arg(long)]
    service: String,
    /// Aktive Generation aus dem unabhängig bestätigten Prüfstand.
    #[arg(long)]
    generation: u64,
    /// Separates privates Verzeichnis für verschlüsselte Sicherungen.
    #[arg(long)]
    backup_directory: PathBuf,
    /// Nur bei der ersten Sicherung des Dienstes einen neuen Schlüsselspeicher anlegen.
    #[arg(long)]
    initialize: bool,
    #[arg(value_enum)]
    operation: Operation,
}

pub(super) struct Inventory {
    pub(super) signer: LocatorSigner,
    pub(super) genesis: RouteVersion,
    pub(super) checkpoint: Digest,
    pub(super) journal: PathBuf,
    pub(super) marker: PathBuf,
    pub(super) exchange: Option<PathBuf>,
    pub(super) recipients: Vec<recipients::Participant>,
    pub(super) plan: Option<operator::Plan>,
    pub(super) publications: Vec<Storage>,
}

#[cfg_attr(test, derive(Clone))]
pub(super) struct Storage {
    pub(super) locator: String,
    pub(super) state: PathBuf,
    pub(super) cache: PathBuf,
    pub(super) nickname: String,
}

fn private_settings(path: &Path, max: usize) -> Result<Zeroizing<Vec<u8>>> {
    let dir = PrivateDirectory::open(path.parent().ok_or(STORAGE)?)?;
    let name = path.file_name().and_then(OsStr::to_str).ok_or(STORAGE)?;
    sealed::read(&dir.dir, name, max)
        .map_err(|_| STORAGE)?
        .ok_or(STORAGE)
}

fn hash(value: impl Serialize) -> Result<Digest> {
    Ok(digest(&serde_json::to_vec(&value).map_err(|_| INVALID)?))
}

fn marker(plane: Plane, path: &Path) -> Result<Option<(Digest, Digest)>> {
    match plane {
        Plane::Client => ClientPublicationFence::retained(path),
        #[cfg(feature = "onion-internal-probe")]
        Plane::Internal => internal::AgentProbeTrial::retained_active(path),
        #[cfg(not(feature = "onion-internal-probe"))]
        Plane::Internal => Err(INVALID),
    }
}

impl Arguments {
    pub(crate) fn run(self, home: &Path, config: &harw_config::ResolvedConfig) -> Result<()> {
        let remote = crate::session_serve_remote::remote_state_dir(home).map_err(|_| STORAGE)?;
        let read = || -> Result<_> {
            let bytes = private_settings(&self.config, 128 * 1024)?;
            let probe = self
                .internal_probe
                .as_deref()
                .map(|p| private_settings(p, 320 * 1024))
                .transpose()?;
            Ok((bytes, probe))
        };
        let inputs = read()?;
        let inventory = match (self.plane, &inputs.1) {
            (Plane::Client, None) => runtime::key_recovery::inventory(&inputs.0, config, &remote)?,
            #[cfg(feature = "onion-internal-probe")]
            (Plane::Internal, Some(probe)) => {
                internal::key_recovery::inventory(&inputs.0, config, probe)?
            }
            _ => {
                return Err(
                    "select the exact plane and supply --internal-probe only for an enabled Internal service",
                );
            }
        };
        self.execute(home, &remote, inventory, || {
            if read()? != inputs
                || crate::session_serve_remote::remote_state_dir(home).map_err(|_| STORAGE)?
                    != remote
            {
                return Err(INVALID);
            }
            Ok(())
        })?;
        println!(
            "Verwaltete Onion-Identität geprüft. Generation {}",
            self.generation
        );
        Ok(())
    }

    fn validate(&self, home: &Path, inv: &Inventory) -> Result<PrivateDirectory> {
        if self.generation == 0
            || (self.initialize && self.operation != Operation::Backup)
            || inv.signer.scope.service != self.service
            || !matches!(
                (self.plane, inv.signer.scope.plane),
                (Plane::Client, RolloverPlane::Client) | (Plane::Internal, RolloverPlane::Internal)
            )
        {
            return Err(INVALID);
        }
        let backup = PrivateDirectory::open(&self.backup_directory)?;
        let custody = home.join(managed::DIRECTORY);
        let mut inventory = vec![&inv.journal, &inv.signer.directory.path];
        inventory.extend(
            inv.recipients
                .iter()
                .flat_map(recipients::Participant::storage_paths),
        );
        inventory.extend(inv.exchange.iter());
        inventory.extend(inv.publications.iter().flat_map(|p| [&p.state, &p.cache]));
        if let Some(plan) = &inv.plan {
            plan.separate_from(inventory.iter().copied())?;
            inventory.extend(plan.backup_paths());
        }
        let disjoint = |a: &Path, b: &Path| !a.starts_with(b) && !b.starts_with(a);
        for (index, path) in inventory.iter().enumerate() {
            if !path.is_absolute()
                || path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
                || inventory[..index]
                    .iter()
                    .any(|other| !disjoint(path, other))
            {
                return Err(STORAGE);
            }
        }
        for path in inventory
            .into_iter()
            .chain([&inv.marker, &self.config])
            .chain(self.internal_probe.iter())
        {
            if !disjoint(path, &backup.path) || !disjoint(path, &custody) {
                return Err(STORAGE);
            }
        }
        if !disjoint(&custody, &backup.path) {
            return Err(STORAGE);
        }
        Ok(backup)
    }

    fn execute(
        &self,
        home: &Path,
        remote: &Path,
        mut inv: Inventory,
        inputs_current: impl Fn() -> Result<()>,
    ) -> Result<()> {
        let backup = self.validate(home, &inv)?;
        let profile = remote.components().collect::<PathBuf>();
        let slot =
            blake3::Hash::from_bytes(hash((&profile, inv.signer.scope.plane, &self.service))?)
                .to_hex()
                .to_string();
        let name = format!("managed-{slot}-{}.v3", self.generation);
        let anchor = inv
            .genesis
            .anchor(&inv.signer.scope, digest(inv.signer.public_key()))
            .map_err(|_| INVALID)?;
        let vault = (!self.initialize)
            .then(|| Vault::open(home, &slot, anchor, false))
            .transpose()
            .map_err(|_| INVALID)?;
        let previous = vault
            .as_ref()
            .map(Vault::current)
            .transpose()
            .map_err(|_| INVALID)?;
        // Replay from the last sealed floor, including skipped generations.
        // Also require the operator's separately retained *exact* checkpoint.
        let floor = previous.as_ref().map_or(inv.checkpoint, |r| r.checkpoint);
        let journal = Journal::open(&inv.journal, inv.signer, inv.genesis, floor, false)?;
        let view = journal.current()?;
        if view.checkpoint != inv.checkpoint
            || view.active.generation != self.generation
            || view.pending.is_some()
            || marker(self.plane, &inv.marker)? != Some((anchor, view.active_record))
        {
            return Err(INVALID);
        }
        let _publication = (self.plane == Plane::Client)
            .then(|| ClientPublicationFence::managed(&inv.marker, anchor))
            .transpose()?;
        if let Some(plan) = &inv.plan
            && let Some(storage) = plan.backup_storage(anchor, &view)?
        {
            inv.publications.push(storage);
        }
        let mut selected = inv
            .publications
            .into_iter()
            .filter(|p| p.locator == view.active.locator);
        let storage = selected.next().ok_or(INVALID)?;
        if selected.next().is_some()
            || storage.nickname.is_empty()
            || storage.nickname.len() > 64
            || !storage
                .nickname
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(INVALID);
        }
        let state = PrivateDirectory::open(&storage.state)?;
        let cache = PrivateDirectory::open(&storage.cache)?;
        let mut identities = std::collections::HashSet::new();
        for root in [
            &state,
            &cache,
            &backup,
            journal.directory(),
            journal.authority_directory(),
        ] {
            let metadata = root.dir.metadata().map_err(|_| STORAGE)?;
            if !identities.insert((metadata.dev(), metadata.ino())) {
                return Err(STORAGE);
            }
        }
        let binding = hash((
            view.active_record,
            &storage.state,
            &storage.cache,
            &storage.nickname,
        ))?;
        let expected = locator(&view.active)?;
        let mut server = OnionServerConfig::new(&storage.state, &storage.cache);
        server.nickname = storage.nickname;
        server.virtual_port = expected.port();
        server.expected_locator = Some(expected.clone());
        let check = || {
            inputs_current()?;
            if self.plane == Plane::Client {
                recipients::verify_enrollment(
                    journal.directory(),
                    remote,
                    journal.scope(),
                    anchor,
                    &inv.recipients,
                )?;
            }
            state.still_owned()?;
            cache.still_owned()?;
            backup.still_owned()?;
            if journal.current()?.revision != view.revision
                || marker(self.plane, &inv.marker)? != Some((anchor, view.active_record))
            {
                return Err(INVALID);
            }
            Ok(())
        };
        let read_key = || {
            sealed::read(
                &state.dir,
                &format!("keystore/hss/{}/{ARTI_KEY}", server.nickname),
                sealed::MAX_KEY,
            )
            .map_err(|_| STORAGE)
        };
        let verify = |key: &[u8]| {
            check()?;
            if OnionServer::stored_identity(&server).map_err(|_| INVALID)?
                != server.expected_locator
                || read_key()?.as_deref().map(Vec::as_slice) != Some(key)
            {
                return Err(INVALID);
            }
            Ok(())
        };
        match self.operation {
            Operation::Backup => {
                let key = read_key()?.ok_or(INVALID)?;
                verify(&key)?;
                let record = Record {
                    checkpoint: view.checkpoint,
                    binding,
                    pin: Pin::new(
                        LocatorGeneration::new(self.generation).map_err(|_| INVALID)?,
                        &expected,
                        &key,
                    ),
                };
                let vault = match vault {
                    Some(v) => v,
                    None => {
                        if backup.file(&name)?.is_some() {
                            return Err(INVALID);
                        }
                        Vault::open(home, &slot, anchor, true).map_err(|_| INVALID)?
                    }
                };
                vault
                    .backup(&backup.dir, &name, previous.as_ref(), &record, &key)
                    .map_err(|_| INVALID)?;
                verify(&key)?;
            }
            Operation::Restore => {
                let record = previous.ok_or(INVALID)?;
                if record.binding != binding
                    || record.pin.generation != self.generation
                    || record.pin.locator != view.active.locator
                {
                    return Err(INVALID);
                }
                let vault = vault.as_ref().ok_or(INVALID)?;
                let key = vault
                    .restore(&backup.dir, &name, &record)
                    .map_err(|_| INVALID)?;
                check()?;
                if let Some(live) = read_key()? {
                    if live.as_slice() != key.as_slice() {
                        return Err(INVALID);
                    }
                } else {
                    install(&state, &server.nickname, &key, || {
                        check()?;
                        if vault.current().map_err(|_| INVALID)? != record {
                            return Err(INVALID);
                        }
                        Ok(())
                    })?;
                }
                verify(&key)?;
            }
        }
        Ok(())
    }
}

fn install(
    state: &PrivateDirectory,
    nickname: &str,
    key: &[u8],
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    use harw_fsutil::{
        AtomicWriteOptions, AtomicWriteOutcome, atomic::write_atomic_at_checked, entry_type_at,
    };
    let mut slot = state.dir.try_clone().map_err(|_| STORAGE)?;
    for part in ["keystore", "hss", nickname] {
        slot = sealed::child(&slot, Path::new(part), true).map_err(|_| STORAGE)?;
    }
    let outcome = write_atomic_at_checked(
        slot.as_fd(),
        OsStr::new(ARTI_KEY),
        key,
        AtomicWriteOptions::private(),
        || {
            check().map_err(std::io::Error::other)?;
            if entry_type_at(slot.as_fd(), Path::new(ARTI_KEY))?.is_some() {
                return Err(std::io::Error::other(INVALID));
            }
            Ok(())
        },
    )
    .map_err(|_| STORAGE)?;
    if !matches!(outcome, AtomicWriteOutcome::Committed) {
        return Err(STORAGE);
    }
    Ok(())
}
