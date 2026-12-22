//! Explicit disposal of the private key directory of a retired generation.
//! The signed journals of every required recipient select the generation. The
//! reviewed inventory alone selects its directory. Nothing here runs without
//! the operator's review of that exact generation, choice and journal.
use super::{members::Member, *};
use harw_fsutil::{EntryType, entry_type_at, read_dir_names, rename_at, same_file_at, unlink_at};
use rustix::fs::{AtFlags, unlinkat};

#[cfg(test)]
mod tests;

const HELD: &str = "generation is active, held, unconfirmed or was never retired";
const UNLISTED: &str = "the reviewed inventory records no storage for the retired generation";
const UNSEALED: &str =
    "no verified archive of this interrupted removal; finish it with delete-retired";
/// Arti keeps one level of introduction point keys below the identity key.
const DEPTH: usize = 4;
const MAX_ENTRIES: usize = 4096;
/// An interrupted first sealing leaves a custody slot without any floor.
const ATTEMPTS: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Draining,
    Unconfirmed,
    Held,
    Retired,
}

impl Standing {
    fn label(self) -> &'static str {
        match self {
            Self::Draining => "draining",
            Self::Unconfirmed => "unconfirmed",
            Self::Held => "held",
            Self::Retired => "retired",
        }
    }
}

struct Superseded {
    version: RouteVersion,
    successor: u64,
    drain_until_ms: u64,
    record: Digest,
    standing: Standing,
}

/// Aborted candidates never appear here, they were never an active generation.
fn superseded(
    view: &store::View,
    members: &[Member],
    settled: bool,
    now: u64,
) -> Result<Vec<Superseded>> {
    let mut rows = Vec::new();
    for state in view.completed.iter() {
        let decision = &state.decision.as_ref().ok_or(INVALID)?.decision;
        let DecisionKind::Commit { drain_until_ms } = decision.kind else {
            continue;
        };
        let offer = &state.offer.offer;
        if offer.prior.generation == view.active.generation {
            return Err(INVALID);
        }
        let mut confirmed = state.progress.committed == state.progress.required;
        for member in members {
            confirmed &= member.confirmed(state)?;
        }
        let standing = if now < drain_until_ms {
            Standing::Draining
        } else if !confirmed {
            Standing::Unconfirmed
        } else if !settled && offer.candidate.generation == view.active.generation {
            Standing::Held
        } else {
            Standing::Retired
        };
        rows.push(Superseded {
            version: offer.prior.clone(),
            successor: offer.candidate.generation,
            drain_until_ms,
            record: decision.commitment().map_err(|_| INVALID)?,
            standing,
        });
    }
    Ok(rows)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presence {
    Present,
    /// Moved out of the publisher's reach, but not completely removed.
    Interrupted,
    Absent,
}

impl Presence {
    fn label(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Interrupted => "removal_interrupted",
            Self::Absent => "absent",
        }
    }
}

/// `keystore/hss/<nickname>` below one publisher's private state directory.
struct KeyDirectory {
    state: PrivateDirectory,
    parent: Option<File>,
    live: String,
    parked: String,
    presence: Presence,
}

impl KeyDirectory {
    fn open(storage: &Storage, generation: u64) -> Result<Self> {
        let state = PrivateDirectory::open(&storage.state)?;
        let live = storage.nickname.clone();
        let parked = format!("{live}-retired-{generation}");
        let mut parent = Some(state.dir.try_clone().map_err(|_| STORAGE)?);
        for part in ["keystore", "hss"] {
            parent = match parent {
                Some(dir) if entry(&dir, part)?.is_some() => Some(child(&dir, part)?),
                _ => None,
            };
        }
        let presence = match &parent {
            None => Presence::Absent,
            Some(dir) => match (entry(dir, &live)?, entry(dir, &parked)?) {
                (None, None) => Presence::Absent,
                (Some(EntryType::Dir), None) => Presence::Present,
                (None, Some(EntryType::Dir)) => Presence::Interrupted,
                _ => return Err(STORAGE),
            },
        };
        Ok(Self {
            state,
            parent,
            live,
            parked,
            presence,
        })
    }

    /// The live key, only if Arti derives the signed locator from it.
    fn verified(&self, storage: &Storage, version: &RouteVersion) -> Result<Zeroizing<Vec<u8>>> {
        let expected = locator(version)?;
        let mut server = OnionServerConfig::new(&storage.state, &storage.cache);
        server.nickname = storage.nickname.clone();
        server.virtual_port = expected.port();
        server.expected_locator = Some(expected);
        if OnionServer::stored_identity(&server).map_err(|_| INVALID)? != server.expected_locator {
            return Err(INVALID);
        }
        sealed::read(
            &self.state.dir,
            &format!("keystore/hss/{}/{ARTI_KEY}", self.live),
            sealed::MAX_KEY,
        )
        .map_err(|_| STORAGE)?
        .ok_or(INVALID)
    }

    /// Rename first, so no publisher can open a partially removed identity.
    /// A repeated call resumes from the renamed directory. Every step works on
    /// the pinned descriptor and refuses links instead of following them.
    fn remove(&self, key: Option<&[u8]>, check: impl Fn() -> Result<()>) -> Result<()> {
        let Some(parent) = &self.parent else {
            return check();
        };
        if self.presence != Presence::Absent {
            let live = self.presence == Presence::Present;
            let dir = child(parent, if live { &self.live } else { &self.parked })?;
            let stored = sealed::read(&dir, ARTI_KEY, sealed::MAX_KEY).map_err(|_| STORAGE)?;
            let matches = match (&stored, key) {
                (Some(stored), Some(key)) => stored.as_slice() == key,
                _ => !live,
            };
            if !matches {
                return Err(INVALID);
            }
            let mut budget = MAX_ENTRIES;
            audit(&dir, DEPTH, &mut budget)?;
            check()?;
            if live {
                rename_at(
                    parent.as_fd(),
                    Path::new(&self.live),
                    Path::new(&self.parked),
                )
                .map_err(|_| STORAGE)?;
            }
            parent.sync_all().map_err(|_| STORAGE)?;
            if !same_file_at(parent.as_fd(), Path::new(&self.parked), &dir).map_err(|_| STORAGE)? {
                return Err(STORAGE);
            }
            if stored.is_some() {
                unlink_at(dir.as_fd(), Path::new(ARTI_KEY)).map_err(|_| STORAGE)?;
                dir.sync_all().map_err(|_| STORAGE)?;
            }
            erase(&dir, DEPTH)?;
            unlinkat(parent, Path::new(&self.parked), AtFlags::REMOVEDIR).map_err(|_| STORAGE)?;
        } else {
            check()?;
        }
        parent.sync_all().map_err(|_| STORAGE)
    }
}

fn entry(dir: &File, name: &str) -> Result<Option<EntryType>> {
    entry_type_at(dir.as_fd(), Path::new(name)).map_err(|_| STORAGE)
}

fn child(dir: &File, name: &str) -> Result<File> {
    sealed::child(dir, Path::new(name), false).map_err(|_| STORAGE)
}

/// Refuse the whole removal before its first effect if anything is not a
/// private directory or a private single-link file.
fn audit(dir: &File, depth: usize, budget: &mut usize) -> Result<()> {
    for name in read_dir_names(dir.as_fd()).map_err(|_| STORAGE)? {
        *budget = budget.checked_sub(1).ok_or(STORAGE)?;
        let name = name.to_str().ok_or(STORAGE)?;
        match entry(dir, name)? {
            Some(EntryType::Dir) if depth > 0 => audit(&child(dir, name)?, depth - 1, budget)?,
            Some(EntryType::File) => {
                let file = open_beneath(dir.as_fd(), Path::new(name), OpenMode::read_only())
                    .map_err(|_| STORAGE)?;
                ensure_private_regular(&file).map_err(|_| STORAGE)?;
                if file.metadata().map_err(|_| STORAGE)?.nlink() != 1 {
                    return Err(STORAGE);
                }
            }
            _ => return Err(STORAGE),
        }
    }
    Ok(())
}

fn erase(dir: &File, depth: usize) -> Result<()> {
    for name in read_dir_names(dir.as_fd()).map_err(|_| STORAGE)? {
        let name = name.to_str().ok_or(STORAGE)?;
        match entry(dir, name)? {
            Some(EntryType::Dir) if depth > 0 => {
                erase(&child(dir, name)?, depth - 1)?;
                unlinkat(dir, Path::new(name), AtFlags::REMOVEDIR).map_err(|_| STORAGE)?;
            }
            Some(EntryType::File) => {
                unlink_at(dir.as_fd(), Path::new(name)).map_err(|_| STORAGE)?;
            }
            _ => return Err(STORAGE),
        }
    }
    dir.sync_all().map_err(|_| STORAGE)
}

/// Each retired generation has its own custody slot. The active service's
/// floor neither moves backwards nor learns about this archive.
fn custody(
    home: &Path,
    seed: Digest,
    anchor: Digest,
    create: bool,
) -> Result<Option<(String, Vault, Option<Record>)>> {
    for attempt in 0..ATTEMPTS {
        let slot = slot(seed, attempt)?;
        let home_dir = sealed::directory(home).map_err(|_| STORAGE)?;
        let floor = match entry(&home_dir, managed::DIRECTORY)? {
            None => None,
            Some(_) => {
                let base = child(&home_dir, managed::DIRECTORY)?;
                match entry(&base, &slot)? {
                    None => None,
                    Some(_) => Some(entry(&child(&base, &slot)?, "floor.v3")?.is_some()),
                }
            }
        };
        match floor {
            None if !create => return Ok(None),
            None => {
                let vault = Vault::open(home, &slot, anchor, true).map_err(|_| INVALID)?;
                return Ok(Some((slot, vault, None)));
            }
            Some(true) => {
                let vault = Vault::open(home, &slot, anchor, false).map_err(|_| INVALID)?;
                let record = vault.current().map_err(|_| INVALID)?;
                return Ok(Some((slot, vault, Some(record))));
            }
            // It never sealed anything. The next slot starts with a new key.
            Some(false) => {}
        }
    }
    Err(STORAGE)
}

fn slot(seed: Digest, attempt: u8) -> Result<String> {
    Ok(blake3::Hash::from_bytes(hash((seed, attempt))?)
        .to_hex()
        .to_string())
}

struct Archive<'a> {
    vault: Vault,
    record: Record,
    directory: &'a PrivateDirectory,
    name: String,
}

impl Archive<'_> {
    fn open(&self) -> Result<Zeroizing<Vec<u8>>> {
        self.vault
            .restore(&self.directory.dir, &self.name, &self.record)
            .map_err(|_| INVALID)
    }
}

pub(super) fn execute(
    options: &Arguments,
    home: &Path,
    remote: &Path,
    mut inv: Inventory,
    inputs_current: impl Fn() -> Result<()>,
) -> Result<serde_json::Value> {
    let backup = options.validate(home, &inv)?;
    let anchor = inv
        .genesis
        .anchor(&inv.signer.scope, digest(inv.signer.public_key()))
        .map_err(|_| INVALID)?;
    let journal = Journal::open(&inv.journal, inv.signer, inv.genesis, inv.checkpoint, false)?;
    let view = journal.current()?;
    if view.checkpoint != inv.checkpoint
        || view.pending.is_some()
        || marker(options.plane, &inv.marker)? != Some((anchor, view.active_record))
    {
        return Err(INVALID);
    }
    let _publication = (options.plane == Plane::Client)
        .then(|| ClientPublicationFence::managed(&inv.marker, anchor))
        .transpose()?;
    let check = || -> Result<()> {
        inputs_current()?;
        enrolled(options.plane, &journal, remote, anchor, &inv.recipients)?;
        if journal.current()?.revision != view.revision
            || marker(options.plane, &inv.marker)? != Some((anchor, view.active_record))
        {
            return Err(INVALID);
        }
        Ok(())
    };
    check()?;
    let members = members::open_all(&inv.recipients, journal.scope(), &view)?;
    let mut settled = true;
    if let Some(plan) = &inv.plan {
        settled = plan.retirement_settled(anchor, &view)?;
        if let Some(storage) = plan.backup_storage(anchor, &view)? {
            inv.publications.push(storage);
        }
    }
    let rows = superseded(&view, &members, settled, now_ms()?)?;
    if options.operation == Operation::ListRetired {
        if options.generation != view.active.generation {
            return Err(INVALID);
        }
        return Ok(list(&view, &rows, &inv.publications));
    }

    let row = rows
        .iter()
        .find(|row| row.version.generation == options.generation)
        .filter(|row| row.standing == Standing::Retired)
        .ok_or(HELD)?;
    let storage = select(&inv.publications, &row.version.locator)?.ok_or(UNLISTED)?;
    let active = select(&inv.publications, &view.active.locator)?.ok_or(INVALID)?;
    let keys = KeyDirectory::open(storage, options.generation)?;
    let cache = PrivateDirectory::open(&storage.cache)?;
    let active_state = PrivateDirectory::open(&active.state)?;
    let active_cache = PrivateDirectory::open(&active.cache)?;
    distinct(
        [
            &keys.state,
            &cache,
            &active_state,
            &active_cache,
            journal.directory(),
            journal.authority_directory(),
        ]
        .into_iter()
        .chain(backup.as_ref())
        .chain(members.iter().flat_map(Member::directories)),
    )?;
    let binding = hash((
        row.record,
        &storage.state,
        &storage.cache,
        &storage.nickname,
    ))?;
    let key = (keys.presence == Presence::Present)
        .then(|| keys.verified(storage, &row.version))
        .transpose()?;
    let operation = match options.operation {
        Operation::ArchiveRetired => "archive_retired",
        Operation::DeleteRetired => "delete_retired",
        _ => return Err(INVALID),
    };
    let review = blake3::Hash::from_bytes(hash((
        "harw.retired-onion-key/v1",
        operation,
        anchor,
        view.checkpoint,
        binding,
        options.generation,
        keys.presence.label(),
        &options.backup_directory,
    ))?)
    .to_hex()
    .to_string();
    let mut report = serde_json::json!({
        "operation": operation, "service": options.service,
        "generation": options.generation, "superseded_by": row.successor,
        "key_directory": keys.presence.label(), "applied": false,
    });
    match &options.confirm {
        None => {
            report["review"] = review.into();
            return Ok(report);
        }
        Some(provided) if *provided != review => {
            return Err("retention review changed; repeat the preview");
        }
        Some(_) => {}
    }

    let current = || -> Result<()> {
        check()?;
        keys.state.still_owned()?;
        cache.still_owned()?;
        for member in &members {
            member.still_current()?;
        }
        backup
            .as_ref()
            .map_or(Ok(()), PrivateDirectory::still_owned)
    };
    if let Some(directory) = &backup {
        let profile = remote.components().collect::<PathBuf>();
        let seed = hash((
            "harw.retired-onion-key.slot/v1",
            &profile,
            journal.scope().plane,
            &options.service,
            options.generation,
        ))?;
        current()?;
        let (slot, vault, previous) =
            custody(home, seed, anchor, key.is_some())?.ok_or(UNSEALED)?;
        let name = format!("retired-{slot}-{}.v3", options.generation);
        let record = match (&key, previous) {
            (Some(key), previous) => {
                let record = Record {
                    checkpoint: view.checkpoint,
                    binding,
                    pin: Pin::new(
                        LocatorGeneration::new(options.generation).map_err(|_| INVALID)?,
                        &locator(&row.version)?,
                        key,
                    ),
                };
                vault
                    .backup(&directory.dir, &name, previous.as_ref(), &record, key)
                    .map_err(|_| INVALID)?;
                record
            }
            (None, Some(record))
                if record.binding == binding
                    && record.pin.generation == options.generation
                    && record.pin.locator == row.version.locator =>
            {
                record
            }
            _ => return Err(UNSEALED),
        };
        let archive = Archive {
            vault,
            record,
            directory,
            name,
        };
        let saved = archive.open()?;
        keys.remove(Some(saved.as_slice()), || {
            current()?;
            archive.open().map(drop)
        })?;
        report["archive"] = archive.name.into();
    } else {
        keys.remove(key.as_deref().map(Vec::as_slice), current)?;
    }
    report["key_directory"] = Presence::Absent.label().into();
    report["applied"] = true.into();
    Ok(report)
}

fn list(view: &store::View, rows: &[Superseded], publications: &[Storage]) -> serde_json::Value {
    let generations = rows
        .iter()
        .map(|row| {
            let keys = match select(publications, &row.version.locator) {
                Ok(Some(storage)) => KeyDirectory::open(storage, row.version.generation)
                    .map_or("unavailable", |keys| keys.presence.label()),
                Ok(None) => "unlisted",
                Err(_) => "unavailable",
            };
            serde_json::json!({
                "generation": row.version.generation, "superseded_by": row.successor,
                "state": row.standing.label(), "drain_until_ms": row.drain_until_ms,
                "key_directory": keys,
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "operation": "list_retired", "active_generation": view.active.generation,
        "generations": generations,
    })
}
