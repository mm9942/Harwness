//! Offline key custody only. Recovery never signs, starts a publisher,
//! advances the journal or reads a storage path from the archive. Retired keys
//! leave the disk only through an explicitly reviewed operator choice.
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

mod members;
mod retired;
#[cfg(test)]
mod tests;

pub(super) const INVALID: &str =
    "managed Onion identity, inventory, authority or backup does not match";
const STORAGE: &str = "unsafe or unavailable managed Onion storage";
const NOTICE: &str = "Die Löschung kann auf SSDs und in älteren Sicherungen nicht garantiert werden. Eine stillgelegte Identität wird nicht wiederhergestellt.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Operation {
    /// Sichert den Schlüssel der aktiven Generation verschlüsselt.
    Backup,
    /// Stellt nur einen fehlenden Schlüssel der aktiven Generation wieder her.
    Restore,
    /// Zeigt abgelöste Generationen, den Verbleib ihrer privaten Schlüssel und die getroffene Wahl.
    ListRetired,
    /// Versiegelt den Schlüssel einer stillgelegten Generation und entfernt danach ihr Schlüsselverzeichnis.
    /// Die Löschung kann auf SSDs und in älteren Sicherungen nicht garantiert werden.
    /// Eine stillgelegte Identität wird nicht wiederhergestellt.
    ArchiveRetired,
    /// Löscht das Schlüsselverzeichnis einer stillgelegten Generation ohne neue Sicherung.
    /// Die Löschung kann auf SSDs und in älteren Sicherungen nicht garantiert werden.
    /// Eine stillgelegte Identität wird nicht wiederhergestellt.
    DeleteRetired,
}

impl Operation {
    fn is_retired(self) -> bool {
        matches!(
            self,
            Self::ListRetired | Self::ArchiveRetired | Self::DeleteRetired
        )
    }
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
    /// Bei archive-retired und delete-retired genau die stillgelegte Generation.
    #[arg(long)]
    generation: u64,
    /// Separates privates Verzeichnis für verschlüsselte Sicherungen.
    /// Entfällt bei list-retired und delete-retired.
    #[arg(long)]
    backup_directory: Option<PathBuf>,
    /// Nur bei der ersten Sicherung des Dienstes einen neuen Schlüsselspeicher anlegen.
    #[arg(long)]
    initialize: bool,
    /// Prüfwert aus dem unveränderten Aufruf von archive-retired oder delete-retired ohne diese Option.
    #[arg(long)]
    confirm: Option<String>,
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

/// The retained roster of this plane still names exactly these recipients.
fn enrolled(
    plane: Plane,
    journal: &Journal,
    remote: &Path,
    anchor: Digest,
    recipients: &[recipients::Participant],
) -> Result<()> {
    match plane {
        Plane::Client => recipients::verify_enrollment(
            journal.directory(),
            remote,
            journal.scope(),
            anchor,
            recipients,
        ),
        #[cfg(feature = "onion-internal-probe")]
        Plane::Internal => {
            internal::key_recovery::verify_enrollment(journal.directory(), anchor, recipients)
        }
        #[cfg(not(feature = "onion-internal-probe"))]
        Plane::Internal => Err(INVALID),
    }
}

fn anchor(inv: &Inventory) -> Result<Digest> {
    inv.genesis
        .anchor(&inv.signer.scope, digest(inv.signer.public_key()))
        .map_err(|_| INVALID)
}

/// The one independently recorded inventory entry of this locator.
fn select<'a>(publications: &'a [Storage], locator: &str) -> Result<Option<&'a Storage>> {
    let mut selected = publications.iter().filter(|p| p.locator == locator);
    let Some(storage) = selected.next() else {
        return Ok(None);
    };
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
    Ok(Some(storage))
}

/// Separate paths can still name the same directory.
fn distinct<'a>(roots: impl IntoIterator<Item = &'a PrivateDirectory>) -> Result<()> {
    let mut identities = std::collections::HashSet::new();
    for root in roots {
        let metadata = root.dir.metadata().map_err(|_| STORAGE)?;
        if !identities.insert((metadata.dev(), metadata.ino())) {
            return Err(STORAGE);
        }
    }
    Ok(())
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
        // Every call takes exclusive leases, which one step must release
        // before the next one starts.
        let inventory = || -> Result<Inventory> {
            match (self.plane, &inputs.1) {
                (Plane::Client, None) => {
                    runtime::key_recovery::inventory(&inputs.0, config, &remote)
                }
                #[cfg(feature = "onion-internal-probe")]
                (Plane::Internal, Some(probe)) => {
                    internal::key_recovery::inventory(&inputs.0, config, probe)
                }
                _ => Err(
                    "select the exact plane and supply --internal-probe only for an enabled Internal service",
                ),
            }
        };
        let inputs_current = || -> Result<()> {
            if read()? != inputs
                || crate::session_serve_remote::remote_state_dir(home).map_err(|_| STORAGE)?
                    != remote
            {
                return Err(INVALID);
            }
            Ok(())
        };
        if self.operation.is_retired() {
            let report = self.retire(home, &remote, inventory, inputs_current)?;
            println!("{report}");
            return Ok(());
        }
        self.execute(home, &remote, inventory()?, inputs_current)?;
        println!(
            "Verwaltete Onion-Identität geprüft. Generation {}",
            self.generation
        );
        Ok(())
    }

    /// List retired keys, or apply one reviewed choice. The choice becomes
    /// durable before its first effect and blocks the identity from then on.
    fn retire(
        &self,
        home: &Path,
        remote: &Path,
        inventory: impl Fn() -> Result<Inventory>,
        inputs_current: impl Fn() -> Result<()>,
    ) -> Result<serde_json::Value> {
        let policy = match self.operation {
            Operation::ArchiveRetired => Some(retention::Policy::Archive),
            Operation::DeleteRetired => Some(retention::Policy::Delete),
            _ => None,
        };
        let inv = inventory()?;
        let (anchor, directory) = (anchor(&inv)?, inv.journal.clone());
        let choices = || retention::load(&PrivateDirectory::open(&directory)?, anchor);
        if policy.is_some() && choices()?.is_held(self.generation) {
            return Err("a removed recipient never confirmed the replacement of this generation");
        }
        let mut review = self.clone();
        if policy.is_some() {
            review.confirm = None;
        }
        // The fresh review also proves that this generation is retired.
        let mut report = retired::execute(&review, home, remote, inv, &inputs_current)?;
        if let (Some(policy), Some(confirm)) = (policy, &self.confirm) {
            if report["review"].as_str() != Some(confirm.as_str()) {
                return Err("retention review changed; repeat the preview");
            }
            self.record(inventory()?, policy)?;
            report = retired::execute(self, home, remote, inventory()?, &inputs_current)?;
            let inv = inventory()?;
            let journal =
                Journal::open(&inv.journal, inv.signer, inv.genesis, inv.checkpoint, false)?;
            retention::complete(journal.directory(), anchor, self.generation)?;
        }
        let choices = choices()?;
        let describe = |row: &mut serde_json::Value, generation| {
            let (retention, completed) = choices.describe(generation);
            row["retention"] = retention.into();
            row["retention_completed"] = completed.into();
        };
        if policy.is_some() {
            describe(&mut report, self.generation);
        } else if let Some(rows) = report["generations"].as_array_mut() {
            for row in rows {
                let generation = row["generation"].as_u64().ok_or(INVALID)?;
                describe(row, generation);
            }
        }
        report["notice"] = NOTICE.into();
        Ok(report)
    }

    /// Bind the choice to the exact Commit that superseded the generation.
    fn record(&self, inv: Inventory, policy: retention::Policy) -> Result<()> {
        let anchor = anchor(&inv)?;
        let journal = Journal::open(&inv.journal, inv.signer, inv.genesis, inv.checkpoint, false)?;
        let view = journal.current()?;
        if view.checkpoint != inv.checkpoint || view.pending.is_some() {
            return Err(INVALID);
        }
        let (prior, decision) = view
            .completed
            .iter()
            .find_map(|state| {
                let decision = &state.decision.as_ref()?.decision;
                let prior = &state.offer.offer.prior;
                (matches!(decision.kind, DecisionKind::Commit { .. })
                    && prior.generation == self.generation)
                    .then_some((prior, decision))
            })
            .ok_or(INVALID)?;
        if prior.generation == view.active.generation || prior.locator == view.active.locator {
            return Err(INVALID);
        }
        let record = decision.commitment().map_err(|_| INVALID)?;
        retention::begin(journal.directory(), anchor, prior, record, policy)
    }

    fn validate(&self, home: &Path, inv: &Inventory) -> Result<Option<PrivateDirectory>> {
        let disposal = matches!(
            self.operation,
            Operation::ArchiveRetired | Operation::DeleteRetired
        );
        let sealed = !matches!(
            self.operation,
            Operation::ListRetired | Operation::DeleteRetired
        );
        if self.backup_directory.is_some() != sealed {
            return Err("supply --backup-directory only to back up, restore or archive a key");
        }
        if self.generation == 0
            || (self.initialize && self.operation != Operation::Backup)
            || (self.confirm.is_some() && !disposal)
            || inv.signer.scope.service != self.service
            || !matches!(
                (self.plane, inv.signer.scope.plane),
                (Plane::Client, RolloverPlane::Client) | (Plane::Internal, RolloverPlane::Internal)
            )
        {
            return Err(INVALID);
        }
        let backup = self
            .backup_directory
            .as_deref()
            .map(PrivateDirectory::open)
            .transpose()?;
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
            if backup.as_ref().is_some_and(|b| !disjoint(path, &b.path))
                || !disjoint(path, &custody)
            {
                return Err(STORAGE);
            }
        }
        if backup
            .as_ref()
            .is_some_and(|b| !disjoint(&custody, &b.path))
        {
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
        let backup = self.validate(home, &inv)?.ok_or(INVALID)?;
        let profile = remote.components().collect::<PathBuf>();
        let slot =
            blake3::Hash::from_bytes(hash((&profile, inv.signer.scope.plane, &self.service))?)
                .to_hex()
                .to_string();
        let name = format!("managed-{slot}-{}.v3", self.generation);
        let anchor = anchor(&inv)?;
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
        if self.operation == Operation::Restore {
            retention::refuse(journal.directory(), anchor, &view.active)?;
        }
        // The envelope only holds the publisher key. Without every journal,
        // authority and exchange of an Internal group it could be restored
        // but never rotated again, so all of them have to be present.
        let members = if self.plane == Plane::Internal {
            members::open_all(&inv.recipients, journal.scope(), &view)?
        } else {
            Vec::new()
        };
        let exchange = if members.is_empty() {
            None
        } else {
            let path = inv.exchange.as_deref().ok_or(INVALID)?;
            Some(PrivateDirectory::open(path)?)
        };
        let _publication = (self.plane == Plane::Client)
            .then(|| ClientPublicationFence::managed(&inv.marker, anchor))
            .transpose()?;
        if let Some(plan) = &inv.plan
            && let Some(storage) = plan.backup_storage(anchor, &view)?
        {
            inv.publications.push(storage);
        }
        let storage = select(&inv.publications, &view.active.locator)?.ok_or(INVALID)?;
        let state = PrivateDirectory::open(&storage.state)?;
        let cache = PrivateDirectory::open(&storage.cache)?;
        distinct(
            [
                &state,
                &cache,
                &backup,
                journal.directory(),
                journal.authority_directory(),
            ]
            .into_iter()
            .chain(&exchange)
            .chain(members.iter().flat_map(members::Member::directories)),
        )?;
        let binding = hash((
            view.active_record,
            &storage.state,
            &storage.cache,
            &storage.nickname,
        ))?;
        let expected = locator(&view.active)?;
        let mut server = OnionServerConfig::new(&storage.state, &storage.cache);
        server.nickname = storage.nickname.clone();
        server.virtual_port = expected.port();
        server.expected_locator = Some(expected.clone());
        let check = || {
            inputs_current()?;
            enrolled(self.plane, &journal, remote, anchor, &inv.recipients)?;
            state.still_owned()?;
            cache.still_owned()?;
            backup.still_owned()?;
            for member in &members {
                member.still_current()?;
            }
            if let Some(exchange) = &exchange {
                exchange.still_owned()?;
            }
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
            Operation::ListRetired | Operation::ArchiveRetired | Operation::DeleteRetired => {
                return Err(INVALID);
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
