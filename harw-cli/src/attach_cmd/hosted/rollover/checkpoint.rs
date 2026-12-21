use std::ffi::OsStr;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::AsFd;
use std::path::Path;
use std::sync::Mutex;

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, open_beneath, write_atomic_at_with_outcome,
};
use harw_protocol::onion_rollover::{Digest, RolloverPlane, RouteScope, VERSION};
use harw_session_remote::rollover::{CheckpointOwner, PinCheckpoint, PinMount, RolloverError};
use serde::{Deserialize, Serialize};

use crate::onion_rollover::PrivateDirectory;

const CHECKPOINT_LIMIT: u64 = 2048;
const LOCK_NAME: &str = "client-checkpoint.lock";
const RECORD_NAME: &str = "client-checkpoint-v1.json";

fn files(scope: &RouteScope) -> (&'static str,&'static str) {
    match scope.plane {
        RolloverPlane::Client => (LOCK_NAME, RECORD_NAME),
        RolloverPlane::Internal => ("internal-checkpoint.lock","internal-checkpoint-v1.json"),
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MountSetting {
    #[default]
    Existing,
    ProvisionIfAbsent,
    ReconcileExisting,
}

impl MountSetting {
    pub(crate) fn policy(self) -> PinMount {
        match self {
            Self::Existing => PinMount::Existing,
            Self::ProvisionIfAbsent => PinMount::ProvisionIfAbsent,
            Self::ReconcileExisting => PinMount::ReconcileExisting,
        }
    }
}

pub(crate) fn independent_layout(journal: &Path, checkpoint: &Path, profile: &Path) -> bool {
    let absolute = |path: &Path| {
        path.is_absolute()
            && !path.components().any(|part| part == std::path::Component::ParentDir)
    };
    absolute(journal)
        && absolute(checkpoint)
        && !checkpoint.starts_with(journal)
        && !journal.starts_with(checkpoint)
        && !checkpoint.starts_with(profile)
        && !profile.starts_with(checkpoint)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointRecord {
    version: u16,
    scope: Digest,
    floor: PinCheckpoint,
}

pub(crate) struct FileCheckpointOwner {
    directory: PrivateDirectory,
    writer: File,
    scope: Digest,
    current: Box<dyn Fn() -> bool + Send + Sync>,
    cas: Mutex<()>,
}

impl FileCheckpointOwner {
    pub(crate) fn open(
        path: &Path,
        scope: &RouteScope,
        provision: bool,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Self, RolloverError> {
        let directory = PrivateDirectory::open(path).map_err(|_| RolloverError::Checkpoint)?;
        let (lock,_) = files(scope);
        let writer = match open_beneath(
            directory.dir.as_fd(),
            Path::new(lock),
            OpenMode::read_write(),
        ) {
            Ok(file) => file,
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    && provision =>
            {
                open_beneath(
                    directory.dir.as_fd(),
                    Path::new(lock),
                    OpenMode {
                        read: true,
                        ..OpenMode::write_create_new(0o600)
                    },
                )
                .map_err(|_| RolloverError::Checkpoint)?
            }
            Err(_) => return Err(RolloverError::Checkpoint),
        };
        directory
            .require_file(&writer)
            .map_err(|_| RolloverError::Checkpoint)?;
        writer.try_lock().map_err(|_| RolloverError::Conflict)?;
        writer.sync_all().map_err(|_| RolloverError::Checkpoint)?;
        directory
            .dir
            .sync_all()
            .map_err(|_| RolloverError::Checkpoint)?;
        Ok(Self {
            directory,
            writer,
            scope: scope.commitment()?,
            current: Box::new(current),
            cas: Mutex::new(()),
        })
    }

    fn authorize(&self, scope: &RouteScope) -> Result<(), RolloverError> {
        if !(self.current)() {
            return Err(RolloverError::Scope);
        }
        self.directory
            .still_owned()
            .map_err(|_| RolloverError::Checkpoint)?;
        if scope.commitment()? != self.scope
            || !self
                .directory
                .same_file(files(scope).0, &self.writer)
                .map_err(|_| RolloverError::Checkpoint)?
        {
            return Err(RolloverError::Checkpoint);
        }
        Ok(())
    }
}

impl CheckpointOwner for FileCheckpointOwner {
    fn current(&self, scope: &RouteScope) -> Result<Option<PinCheckpoint>, RolloverError> {
        self.authorize(scope)?;
        let Some(file) = self
            .directory
            .file(files(scope).1)
            .map_err(|_| RolloverError::Checkpoint)?
        else {
            return Ok(None);
        };
        let data = bounded(&file, CHECKPOINT_LIMIT)?;
        let record: CheckpointRecord =
            serde_json::from_slice(&data).map_err(|_| RolloverError::Checkpoint)?;
        if record.scope != self.scope
            || record.version != VERSION
            || !self
                .directory
                .same_file(files(scope).1, &file)
                .map_err(|_| RolloverError::Checkpoint)?
        {
            return Err(RolloverError::Checkpoint);
        }
        // A prior rename that lost its sync result must become durable before
        // this independent floor authorizes a send or acquisition.
        file.sync_all().map_err(|_| RolloverError::Checkpoint)?;
        self.directory
            .dir
            .sync_all()
            .map_err(|_| RolloverError::Checkpoint)?;
        Ok(Some(record.floor))
    }

    fn compare_and_set(
        &self,
        scope: &RouteScope,
        expected: Option<PinCheckpoint>,
        floor: PinCheckpoint,
    ) -> Result<(), RolloverError> {
        let _guard = self.cas.lock().map_err(|_| RolloverError::Checkpoint)?;
        if self.current(scope)? != expected {
            return Err(RolloverError::Checkpoint);
        }
        let record = CheckpointRecord {
            version: VERSION,
            scope: self.scope,
            floor,
        };
        let bytes = serde_json::to_vec(&record).map_err(|_| RolloverError::Checkpoint)?;
        match write_atomic_at_with_outcome(
            self.directory.dir.as_fd(),
            OsStr::new(files(scope).1),
            &bytes,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => self.authorize(scope),
            _ => Err(RolloverError::Checkpoint),
        }
    }
}

pub(crate) fn bounded(file: &File, limit: u64) -> Result<Vec<u8>, RolloverError> {
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| RolloverError::Storage)?;
    if bytes.len() as u64 > limit {
        return Err(RolloverError::Capacity);
    }
    Ok(bytes)
}
