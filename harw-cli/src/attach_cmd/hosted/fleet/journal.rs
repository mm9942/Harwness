//! Durable readback selectors. No runtime credential or replayable intent is stored.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, same_file_at,
    write_atomic_at_with_outcome,
};
use serde::{Deserialize, Serialize};

use super::super::receipts::Caller;

const DIR: &str = "hosted-fleet-receipts";
const FILE: &str = "receipts.json";
const MAX_ENTRIES: usize = 32;
const MAX_BYTES: u64 = 256 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Peer {
    pub(super) alias: String,
    pub(super) node: String,
    pub(super) pin: String,
    pub(super) onion: String,
}

impl Peer {
    fn overlaps(&self, other: &Self) -> bool {
        self.alias == other.alias
            || self.node == other.node
            || self.pin == other.pin
            || self.onion == other.onion
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FullPeer {
    pub(super) peer: Peer,
    pub(super) public_key: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HandoverRoute {
    pub(super) config_digest: String,
    pub(super) baseline: FullPeer,
    pub(super) predecessor: FullPeer,
    pub(super) candidate: FullPeer,
    pub(super) predecessor_generation: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Kind {
    Handover,
    Process { profile: String },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) id: String,
    pub(super) fleet: String,
    pub(super) caller: Caller,
    pub(super) source: Peer,
    pub(super) kind: Kind,
    pub(super) token: String,
    pub(super) settled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) handover_route: Option<HandoverRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) committed_generation: Option<u64>,
}

impl Record {
    fn baseline(&self) -> &Peer {
        self.handover_route
            .as_ref()
            .map_or(&self.source, |route| &route.baseline.peer)
    }

    fn same_operation(&self, other: &Self) -> bool {
        self.id == other.id
            && self.fleet == other.fleet
            && self.caller == other.caller
            && self.source == other.source
            && self.kind == other.kind
            && self.token == other.token
            && self.handover_route == other.handover_route
    }

    fn blocks(&self, next: &Self) -> bool {
        !self.settled
            && self.caller == next.caller
            && self.fleet == next.fleet
            && match (&self.kind, &next.kind) {
                (Kind::Handover, Kind::Handover) => true,
                (Kind::Process { profile: a }, Kind::Process { profile: b }) => {
                    a == b
                        && self.source.node == next.source.node
                        && self.source.pin == next.source.pin
                }
                _ => false,
            }
    }
}

pub(super) enum Routing<'a> {
    Configured,
    Committed {
        record: &'a Record,
        generation: u64,
        mode: RouteMode,
    },
    Unconfirmed(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RouteMode {
    RetainedCandidate,
    ConfiguredSuccessor,
    ConfiguredReturn,
}

pub(super) struct Journal {
    dir: File,
    _lock: File,
    records: Records,
}

impl Journal {
    pub(super) fn read(profile: &Path) -> io::Result<Records> {
        let parent = open_parent(profile)?;
        let dir = match open_directory(&parent) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Records::default()),
            Err(error) => return Err(error),
        };
        let _lock = match open_lock(&dir, false) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A first writer can create the directory just before the lock.
                // A missing lock with data already present is inconsistent.
                return match open_beneath(dir.as_fd(), Path::new(FILE), OpenMode::read_only()) {
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => {
                        Ok(Records::default())
                    }
                    Err(other) => Err(other),
                    Ok(_) => Err(error),
                };
            }
            Err(error) => return Err(error),
        };
        read_records(&dir)
    }

    pub(super) fn open(profile: &Path) -> io::Result<Self> {
        let parent = open_parent(profile)?;
        mkdir_at(parent.as_fd(), Path::new(DIR), 0o700)?;
        let dir = open_directory(&parent)?;
        let lock = open_lock(&dir, true)?;
        parent.sync_all()?;
        let records = read_records(&dir)?;
        Ok(Self {
            dir,
            _lock: lock,
            records,
        })
    }

    pub(super) fn records(&self) -> &Records {
        &self.records
    }
}

fn open_parent(profile: &Path) -> io::Result<File> {
    let parent = File::from(open_dir_nofollow(profile)?);
    ensure_owned_directory(&parent)?;
    Ok(parent)
}

fn open_directory(parent: &File) -> io::Result<File> {
    let dir = open_dir_at(parent.as_fd(), Path::new(DIR))?;
    ensure_owned_directory(&dir)?;
    if dir.metadata()?.mode() & 0o077 != 0 {
        return Err(io::Error::other("Fleet receipt directory is not private"));
    }
    Ok(dir)
}

fn open_lock(dir: &File, write: bool) -> io::Result<File> {
    let mode = if write {
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        }
    } else {
        OpenMode::read_only()
    };
    let lock = open_beneath(dir.as_fd(), Path::new("lock"), mode)?;
    ensure_private_regular(&lock)?;
    let locked = if write {
        lock.try_lock()
    } else {
        lock.try_lock_shared()
    };
    locked.map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => {
            io::Error::new(io::ErrorKind::WouldBlock, "Fleet receipt journal busy")
        }
        std::fs::TryLockError::Error(error) => error,
    })?;
    if lock.metadata()?.nlink() != 1 || !same_file_at(dir.as_fd(), Path::new("lock"), &lock)? {
        return Err(io::Error::other("Fleet receipt lock changed"));
    }
    Ok(lock)
}

fn read_records(dir: &File) -> io::Result<Records> {
    let file = match open_beneath(dir.as_fd(), Path::new(FILE), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Records::default()),
        Err(error) => return Err(error),
    };
    ensure_private_regular(&file)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(
            "Fleet receipt journal exceeds its byte limit",
        ));
    }
    let records = match serde_json::from_slice(&bytes)? {
        StoredRecords::Current(records) => records,
        StoredRecords::Legacy(rows) => Records {
            rows,
            ..Records::default()
        },
    };
    if records.rows.len() > MAX_ENTRIES {
        return Err(io::Error::other(
            "Fleet receipt journal exceeds its entry limit",
        ));
    }
    Ok(records)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredRecords {
    Current(Records),
    Legacy(Vec<Record>),
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Records {
    rows: Vec<Record>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired: Vec<RetiredBaseline>,
}

// Evicted records contribute only a fence. They cannot select an authority.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredBaseline {
    fleet: String,
    peer: Peer,
    config_digests: Vec<String>,
}

impl Records {
    pub(super) fn entries<'a>(
        &'a self,
        caller: &'a Caller,
        fleet: &'a str,
    ) -> impl Iterator<Item = &'a Record> {
        self.rows
            .iter()
            .rev()
            .filter(move |record| record.caller == *caller && record.fleet == fleet)
    }

    pub(super) fn routing(
        &self,
        caller: &Caller,
        fleet: &str,
        baseline: &FullPeer,
        config_digest: &str,
    ) -> Routing<'_> {
        let stale = || {
            Routing::Unconfirmed(
                "This Fleet configuration previously selected a retired hub. Explicitly configure the currently authorized hub.",
            )
        };
        let departure = |record: &Record| {
            record.kind == Kind::Handover
                && record.fleet == fleet
                && (record.baseline().overlaps(&baseline.peer)
                    || record.source.overlaps(&baseline.peer))
        };
        let mut retired = self
            .retired
            .iter()
            .filter(|fence| fence.fleet == fleet && fence.peer.overlaps(&baseline.peer));
        let Some((index, last)) = self
            .rows
            .iter()
            .enumerate()
            .rev()
            .find(|(_, record)| record.kind == Kind::Handover && record.fleet == fleet)
        else {
            if retired.next().is_some() {
                return stale();
            }
            return Routing::Configured;
        };
        let outgoing = departure(last);
        let incoming = last
            .handover_route
            .as_ref()
            .is_some_and(|route| route.candidate.peer.overlaps(&baseline.peer));
        let mut earlier = self.rows[..index].iter().filter(|row| departure(row));
        if !outgoing && !incoming {
            return if earlier.next().is_some() || retired.next().is_some() {
                stale()
            } else {
                Routing::Configured
            };
        }
        if &last.caller != caller {
            return Routing::Unconfirmed(
                "The enrolled Fleet caller changed. Explicitly configure the currently authorized hub.",
            );
        }
        let Some(route) = &last.handover_route else {
            return Routing::Unconfirmed(
                "A retained handover lacks an exact successor selection. Look up the original receipt.",
            );
        };
        if outgoing && (route.config_digest != config_digest || &route.baseline != baseline) {
            return Routing::Unconfirmed(
                "The Fleet configuration or original hub pin changed after a handover. Review the saved receipt and explicitly configure the current hub.",
            );
        }
        let Some(generation) = last.committed_generation else {
            return Routing::Unconfirmed(
                "Handover outcome remains unconfirmed. Look up the original receipt before using a coordinator.",
            );
        };
        if !last.settled
            || route.predecessor_generation.checked_add(1) != Some(generation)
            || route.predecessor.peer != last.source
        {
            return Routing::Unconfirmed("The saved handover route is inconsistent.");
        }
        let mode = if outgoing {
            RouteMode::RetainedCandidate
        } else {
            if &route.candidate != baseline {
                return Routing::Unconfirmed(
                    "The committed successor pin, address or configured role changed. Current authority is unconfirmed.",
                );
            }
            if earlier.clone().any(|row| {
                row.handover_route
                    .as_ref()
                    .is_some_and(|route| route.config_digest == config_digest)
            }) || retired.clone().any(|fence| {
                fence
                    .config_digests
                    .iter()
                    .any(|digest| digest == config_digest)
            }) {
                return stale();
            }
            if earlier.next().is_some() || retired.next().is_some() {
                RouteMode::ConfiguredReturn
            } else {
                RouteMode::ConfiguredSuccessor
            }
        };
        Routing::Committed {
            record: last,
            generation,
            mode,
        }
    }

    fn routing_head(&self, index: usize) -> bool {
        let row = &self.rows[index];
        if row.kind != Kind::Handover {
            return false;
        }
        !self.rows[index + 1..]
            .iter()
            .any(|next| next.kind == Kind::Handover && next.fleet == row.fleet)
    }

    fn remember_departure(&mut self, record: &Record, peer: &Peer) {
        let digest = record
            .handover_route
            .as_ref()
            .map(|route| &route.config_digest);
        if let Some(fence) = self
            .retired
            .iter_mut()
            .find(|fence| fence.fleet == record.fleet && &fence.peer == peer)
        {
            if let Some(digest) = digest.filter(|digest| !fence.config_digests.contains(digest)) {
                fence.config_digests.push(digest.clone());
            }
        } else {
            self.retired.push(RetiredBaseline {
                fleet: record.fleet.clone(),
                peer: peer.clone(),
                config_digests: digest.cloned().into_iter().collect(),
            });
        }
    }
}

impl Journal {
    pub(super) fn reserve(mut self, next: Record) -> Result<(), String> {
        if self
            .records
            .rows
            .iter()
            .any(|record| record.id == next.id || record.blocks(&next))
        {
            return Err("A matching Fleet operation has an unresolved receipt. Look it up before another submission.".into());
        }
        if let Some(route) = &next.handover_route {
            let current = self.records.routing(
                &next.caller,
                &next.fleet,
                &route.baseline,
                &route.config_digest,
            );
            let aligned = match current {
                Routing::Configured => route.predecessor == route.baseline,
                Routing::Committed {
                    record,
                    generation,
                    mode,
                } => {
                    mode != RouteMode::RetainedCandidate
                        && record
                            .handover_route
                            .as_ref()
                            .is_some_and(|prior| prior.candidate == route.predecessor)
                        && generation == route.predecessor_generation
                }
                Routing::Unconfirmed(_) => false,
            };
            if !aligned
                || next.kind != Kind::Handover
                || route.baseline != route.predecessor
                || next.source != route.predecessor.peer
                || next.committed_generation.is_some()
            {
                return Err("The Fleet coordinator selection changed before submission.".into());
            }
        }
        self.records.rows.push(next);
        self.save()
    }

    pub(super) fn settle(mut self, exact: &Record) -> Result<(), String> {
        let record = self
            .records
            .rows
            .iter_mut()
            .find(|row| row.same_operation(exact))
            .ok_or("The original Fleet receipt record changed.")?;
        if record.handover_route.is_some() && record.committed_generation.is_none() {
            return Err(
                "A retained handover can only settle with an exact committed generation.".into(),
            );
        }
        record.settled = true;
        self.save()
    }

    pub(super) fn record_commit(self, exact: &Record, generation: u64) -> Result<(), String> {
        self.save_commit(exact, generation, None)
    }

    /// Updates a pre-routing-format record after explicit authenticated readback.
    pub(super) fn recover_commit(
        self,
        exact: &Record,
        generation: u64,
        recovered: HandoverRoute,
    ) -> Result<(), String> {
        if exact.handover_route.is_some() || recovered.predecessor != recovered.baseline {
            return Err("The original legacy handover binding changed.".into());
        }
        self.save_commit(exact, generation, Some(recovered))
    }

    fn save_commit(
        mut self,
        exact: &Record,
        generation: u64,
        recovered: Option<HandoverRoute>,
    ) -> Result<(), String> {
        let record = self
            .records
            .rows
            .iter_mut()
            .find(|row| row.same_operation(exact))
            .ok_or("The original Fleet receipt record changed.")?;
        let route = record
            .handover_route
            .as_ref()
            .or(recovered.as_ref())
            .ok_or("No original successor binding was retained.")?;
        if record.kind != Kind::Handover
            || route.predecessor.peer != record.source
            || route.predecessor_generation.checked_add(1) != Some(generation)
            || record
                .committed_generation
                .is_some_and(|old| old != generation)
        {
            return Err("Committed generation does not match the retained handover.".into());
        }
        if record.committed_generation == Some(generation) && record.settled && recovered.is_none()
        {
            return Ok(());
        }
        if let Some(recovered) = recovered {
            record.handover_route = Some(recovered);
        }
        record.settled = true;
        record.committed_generation = Some(generation);
        self.save()
    }

    fn save(mut self) -> Result<(), String> {
        let bytes = loop {
            let bytes = serde_json::to_vec(&self.records).map_err(|error| error.to_string())?;
            if self.records.rows.len() <= MAX_ENTRIES && bytes.len() as u64 <= MAX_BYTES {
                break bytes;
            }
            let oldest = self
                .records
                .rows
                .iter()
                .enumerate()
                .find(|(index, record)| record.settled && !self.records.routing_head(*index))
                .map(|(index, _)| index)
                .ok_or("Fleet receipt storage is full of unresolved operations or retained coordinator selections.")?;
            let removed = self.records.rows.remove(oldest);
            if removed.kind == Kind::Handover {
                self.records
                    .remember_departure(&removed, removed.baseline());
                if &removed.source != removed.baseline() {
                    self.records.remember_departure(&removed, &removed.source);
                }
            }
        };
        match write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
        )
        .map_err(|error| error.to_string())?
        {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(error) => Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn caller() -> Caller {
        Caller {
            node: "owner".into(),
            key_fingerprint: "caller-pin".into(),
        }
    }

    fn record(id: &str, kind: Kind) -> Record {
        Record {
            id: id.into(),
            fleet: "test-fleet".into(),
            caller: caller(),
            source: Peer {
                alias: "original".into(),
                node: "worker".into(),
                pin: "worker-pin".into(),
                onion: "original-route".into(),
            },
            kind,
            token: format!("opaque-{id}"),
            settled: false,
            handover_route: None,
            committed_generation: None,
        }
    }

    #[test]
    fn fleet_original_receipt_survives_reload_and_unknown_blocks_resubmission() -> TestResult {
        let home = tempfile::tempdir()?;
        let original = record("first", Kind::Handover);
        Journal::open(home.path())?.reserve(original.clone())?;
        let reopened = Journal::read(home.path())?;
        let owner = caller();
        let recovered = reopened
            .entries(&owner, "test-fleet")
            .next()
            .ok_or("missing retained operation")?;
        assert!(recovered.same_operation(&original));
        let other_owner = Caller {
            key_fingerprint: "changed".into(),
            ..owner.clone()
        };
        assert_eq!(reopened.entries(&other_owner, "test-fleet").count(), 0);
        assert_eq!(reopened.entries(&owner, "other-fleet").count(), 0);
        let another = record("second", Kind::Handover);
        assert!(
            Journal::open(home.path())?
                .reserve(another.clone())
                .is_err()
        );
        let mut wrong = original.clone();
        wrong.source.pin = "changed".into();
        assert!(Journal::open(home.path())?.settle(&wrong).is_err());
        Journal::open(home.path())?.settle(&original)?;
        Journal::open(home.path())?.reserve(another)?;
        Ok(())
    }

    #[test]
    fn reading_fleet_status_does_not_create_receipt_storage() -> TestResult {
        let home = tempfile::tempdir()?;
        assert!(
            Journal::read(home.path())?
                .entries(&caller(), "test-fleet")
                .next()
                .is_none()
        );
        assert!(!home.path().join(DIR).exists());
        Ok(())
    }

    #[test]
    fn receipt_eviction_keeps_the_current_coordinator_selection() -> TestResult {
        let home = tempfile::tempdir()?;
        let mut transfer = record("routing-head", Kind::Handover);
        let baseline = FullPeer {
            peer: transfer.source.clone(),
            public_key: "full-a".into(),
        };
        let mut candidate = baseline.clone();
        candidate.peer.alias = "successor".into();
        candidate.peer.node = "hub-b".into();
        candidate.public_key = "full-b".into();
        transfer.handover_route = Some(HandoverRoute {
            config_digest: "config-a".into(),
            baseline: baseline.clone(),
            predecessor: baseline.clone(),
            candidate,
            predecessor_generation: 8,
        });
        Journal::open(home.path())?.reserve(transfer.clone())?;
        Journal::open(home.path())?.record_commit(&transfer, 9)?;
        for index in 0..MAX_ENTRIES + 2 {
            let process = record(
                &format!("process-{index}"),
                Kind::Process {
                    profile: "fixed".into(),
                },
            );
            Journal::open(home.path())?.reserve(process.clone())?;
            Journal::open(home.path())?.settle(&process)?;
        }
        let journal = Journal::read(home.path())?;
        assert_eq!(
            journal.entries(&transfer.caller, &transfer.fleet).count(),
            MAX_ENTRIES
        );
        assert!(matches!(
            journal.routing(&transfer.caller, &transfer.fleet, &baseline, "config-a"),
            Routing::Committed { record, generation: 9, .. } if record.same_operation(&transfer)
        ));
        assert!(
            !journal
                .entries(&transfer.caller, &transfer.fleet)
                .any(|record| record.id == "process-0")
        );
        Ok(())
    }

    #[test]
    fn older_receipt_array_reopens_without_containing_routing_authority() -> TestResult {
        let home = tempfile::tempdir()?;
        let mut row = record("legacy", Kind::Handover);
        row.settled = true;
        let baseline = FullPeer {
            peer: row.source.clone(),
            public_key: "full-a".into(),
        };
        let writer = Journal::open(home.path())?;
        let bytes = serde_json::to_vec(&[&row])?;
        assert!(matches!(
            write_atomic_at_with_outcome(
                writer.dir.as_fd(),
                OsStr::new(FILE),
                &bytes,
                AtomicWriteOptions::private(),
            )?,
            AtomicWriteOutcome::Committed
        ));
        drop(writer);

        let reopened = Journal::read(home.path())?;
        assert!(
            reopened
                .entries(&caller(), "test-fleet")
                .any(|old| old.same_operation(&row))
        );
        assert!(matches!(
            reopened.routing(&caller(), "test-fleet", &baseline, "new-format"),
            Routing::Unconfirmed(_)
        ));
        Ok(())
    }

    #[test]
    fn routine_moves_can_evict_old_receipts_without_reviving_old_selections() -> TestResult {
        fn binding(index: usize) -> FullPeer {
            FullPeer {
                peer: Peer {
                    alias: format!("alias-{index}"),
                    node: format!("node-{index}"),
                    pin: format!("fingerprint-{index}"),
                    onion: format!("address-{index}"),
                },
                public_key: format!("{index:04x}").repeat(976),
            }
        }

        let home = tempfile::tempdir()?;
        for index in 0..MAX_ENTRIES + 4 {
            let predecessor = binding(index);
            let mut transfer = record(&format!("transfer-{index}"), Kind::Handover);
            transfer.source = predecessor.peer.clone();
            transfer.handover_route = Some(HandoverRoute {
                config_digest: format!("config-{index}"),
                baseline: predecessor.clone(),
                predecessor,
                candidate: binding(index + 1),
                predecessor_generation: index as u64 + 1,
            });
            Journal::open(home.path())?.reserve(transfer.clone())?;
            Journal::open(home.path())?.record_commit(&transfer, index as u64 + 2)?;
        }

        let records = Journal::read(home.path())?;
        assert!(matches!(
            records.routing(&caller(), "test-fleet", &binding(0), "config-0"),
            Routing::Unconfirmed(_)
        ));
        let index = MAX_ENTRIES + 3;
        assert!(matches!(
            records.routing(&caller(), "test-fleet", &binding(index), &format!("config-{index}")),
            Routing::Committed { generation, .. } if generation == index as u64 + 2
        ));
        assert!(
            !records
                .entries(&caller(), "test-fleet")
                .any(|row| row.id == "transfer-0")
        );

        let predecessor = binding(index + 1);
        let mut returning = record("returning", Kind::Handover);
        returning.source = predecessor.peer.clone();
        returning.handover_route = Some(HandoverRoute {
            config_digest: "config-return".into(),
            baseline: predecessor.clone(),
            predecessor,
            candidate: binding(0),
            predecessor_generation: index as u64 + 2,
        });
        Journal::open(home.path())?.reserve(returning.clone())?;
        Journal::open(home.path())?.record_commit(&returning, index as u64 + 3)?;
        let reopened = Journal::read(home.path())?;
        assert!(matches!(
            reopened.routing(&caller(), "test-fleet", &binding(0), "config-0"),
            Routing::Unconfirmed(_)
        ));
        assert!(matches!(
            reopened.routing(&caller(), "test-fleet", &binding(0), "new-config-0"),
            Routing::Committed {
                mode: RouteMode::ConfiguredReturn,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn fleet_fixed_profile_keeps_exact_receipt_without_blocking_a_different_profile() -> TestResult
    {
        let home = tempfile::tempdir()?;
        let original = record(
            "first",
            Kind::Process {
                profile: "fixed".into(),
            },
        );
        Journal::open(home.path())?.reserve(original.clone())?;
        assert!(
            Journal::open(home.path())?
                .reserve(record("repeat", original.kind.clone()))
                .is_err()
        );
        Journal::open(home.path())?.reserve(record(
            "separate",
            Kind::Process {
                profile: "different".into(),
            },
        ))?;
        Ok(())
    }
}
