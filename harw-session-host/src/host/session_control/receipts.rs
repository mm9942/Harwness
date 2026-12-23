//! The durable receipts of controls, one private file for each request.
//!
//! A receipt is created before its effect and never replaced by another
//! request. It holds digests, but not the text of an instruction.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::{fd::AsFd as _, unix::fs::PermissionsExt as _};
use std::path::Path;
use std::time::{Duration, SystemTime};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, read_dir_names,
    unlink_at, write_atomic_at_with_outcome,
};
use harw_protocol::uia::AssistantInstanceId;
use harw_types::{ContentDigest, DeviceId, SessionId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{ControlChange, ControlRequest, ControlState};
use crate::error::HostError;

/// Below the state directory of the host.
const DIRECTORY: &str = "session-control";
const VERSION: u8 = 1;
const MAX_BYTES: u64 = 4 * 1024;
const MAX_RECEIPTS: usize = 4096;
/// A review ends after seconds. Older receipts only answer late questions.
const KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Steer,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    /// Nothing more is known than that the effect was about to happen.
    Started,
    /// The instruction waits in the queue of the chat, or it left the queue.
    Accepted,
    /// The turn ended as asked.
    Ended,
    /// The turn had ended without this request.
    AlreadyEnded,
    /// It will never be known.
    Unknown,
}

/// The identity of one request. It names the receipt and what it asked for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Key {
    request: ContentDigest,
    change: ContentDigest,
}

impl Key {
    pub(super) fn of(request: &ControlRequest<'_>) -> Result<Self, HostError> {
        let text = match request.change {
            ControlChange::Steer { text } => Some(text),
            ControlChange::Stop => None,
        };
        Ok(Self {
            request: digest(&(
                "harw.session-control.request/v1",
                &request.instance.key.instance_id,
                request.request_id,
            ))?,
            change: digest(&(
                "harw.session-control.change/v1",
                request.session,
                request.expected,
                text,
            ))?,
        })
    }
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| HostError::Protocol("A control request is malformed".into()))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stored {
    version: u8,
    /// Digest of the instance and the request ID, which also names the file.
    request: ContentDigest,
    device: DeviceId,
    key_fingerprint: [u8; 32],
    instance: AssistantInstanceId,
    session: SessionId,
    kind: Kind,
    /// Digest of the chat, its expected revision and the instruction.
    change: ContentDigest,
    host_epoch: u64,
    phase: Phase,
    recorded_at: Timestamp,
}

impl Stored {
    pub(super) fn new(
        request: &ControlRequest<'_>,
        key: Key,
        host_epoch: u64,
        phase: Phase,
    ) -> Self {
        Self {
            version: VERSION,
            request: key.request,
            device: request.member.device.clone(),
            key_fingerprint: request.member.key_fingerprint,
            instance: request.instance.key.instance_id.clone(),
            session: request.session.clone(),
            kind: match request.change {
                ControlChange::Steer { .. } => Kind::Steer,
                ControlChange::Stop => Kind::Stop,
            },
            change: key.change,
            host_epoch,
            phase,
            recorded_at: Timestamp::now(),
        }
    }

    /// Whether the same device asks for the same change again.
    pub(super) fn repeats(&self, request: &ControlRequest<'_>, key: Key) -> bool {
        self.device == request.member.device
            && self.key_fingerprint == request.member.key_fingerprint
            && self.instance == request.instance.key.instance_id
            && self.session == *request.session
            && self.change == key.change
    }

    pub(super) fn is(&self, key: Key) -> bool {
        self.request == key.request
    }

    pub(super) fn session(&self) -> &SessionId {
        &self.session
    }

    pub(super) fn recorded_at(&self) -> Timestamp {
        self.recorded_at
    }

    /// The file could not be completed, so later answers will not know more.
    pub(super) fn forget(&mut self) {
        self.phase = Phase::Unknown;
    }

    /// `waiting`: the running turn of this process still carries the request.
    pub(super) fn state(&self, waiting: bool, host_epoch: u64) -> ControlState {
        match self.phase {
            Phase::Accepted => ControlState::Accepted,
            Phase::Ended => ControlState::Ended,
            Phase::AlreadyEnded => ControlState::AlreadyEnded,
            Phase::Started
                if waiting && self.kind == Kind::Stop && self.host_epoch == host_epoch =>
            {
                ControlState::Requested
            }
            Phase::Started | Phase::Unknown => ControlState::OutcomeUnknown,
        }
    }
}

/// The receipts below the state directory of one host.
pub(super) struct Receipts<'a>(&'a Path);

impl<'a> Receipts<'a> {
    pub(super) fn new(state_dir: &'a Path) -> Self {
        Self(state_dir)
    }

    fn open(&self, create: bool) -> Result<Option<File>, HostError> {
        let name = Path::new(DIRECTORY);
        let state = File::from(open_dir_nofollow(self.0).map_err(unusable)?);
        if create && mkdir_at(state.as_fd(), name, 0o700).map_err(unusable)? {
            state.sync_all().map_err(unusable)?;
        }
        let directory = match open_dir_at(state.as_fd(), name) {
            Ok(directory) => directory,
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unusable(error)),
        };
        ensure_owned_directory(&directory).map_err(unusable)?;
        let mode = directory.metadata().map_err(unusable)?.permissions().mode();
        if mode & 0o777 != 0o700 {
            return Err(damaged());
        }
        Ok(Some(directory))
    }

    /// `None` only if there is no such receipt. A damaged one is an error.
    pub(super) fn read(&self, key: Key) -> Result<Option<Stored>, HostError> {
        let Some(directory) = self.open(false)? else {
            return Ok(None);
        };
        let name = file_name(&key.request);
        let file = match open_beneath(directory.as_fd(), Path::new(&name), OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unusable(error)),
        };
        ensure_private_regular(&file).map_err(unusable)?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(unusable)?;
        (bytes.len() as u64 <= MAX_BYTES)
            .then(|| serde_json::from_slice::<Stored>(&bytes).ok())
            .flatten()
            .filter(|stored| stored.version == VERSION && stored.is(key))
            .map(Some)
            .ok_or_else(damaged)
    }

    /// Durable before the effect. An existing receipt is never replaced.
    pub(super) fn create(&self, stored: &Stored) -> Result<(), HostError> {
        let bytes = encode(stored)?;
        let directory = self.open(true)?.ok_or_else(damaged)?;
        limit(&directory)?;
        let mut file = open_beneath(
            directory.as_fd(),
            Path::new(&file_name(&stored.request)),
            OpenMode::write_create_new(0o600),
        )
        .map_err(unusable)?;
        file.write_all(&bytes).map_err(unusable)?;
        file.sync_all().map_err(unusable)?;
        directory.sync_all().map_err(unusable)
    }

    /// Record what is known after the effect.
    pub(super) fn settle(&self, stored: &mut Stored, phase: Phase) -> Result<(), HostError> {
        stored.phase = phase;
        stored.recorded_at = Timestamp::now();
        let bytes = encode(stored)?;
        let directory = self.open(false)?.ok_or_else(damaged)?;
        match write_atomic_at_with_outcome(
            directory.as_fd(),
            OsStr::new(&file_name(&stored.request)),
            &bytes,
            AtomicWriteOptions::private(),
        )
        .map_err(unusable)?
        {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(error) => Err(unusable(error)),
        }
    }
}

fn file_name(request: &ContentDigest) -> String {
    format!("control-{request}.json")
}

fn damaged() -> HostError {
    HostError::Storage("The receipt of a chat control is unreadable".into())
}

/// Only the kind of the failure, because a message could name a file.
fn unusable(error: io::Error) -> HostError {
    HostError::Storage(format!(
        "The receipts of chat controls are unavailable: {}",
        error.kind()
    ))
}

fn encode(stored: &Stored) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(stored)
        .ok()
        .filter(|bytes| bytes.len() as u64 <= MAX_BYTES)
        .ok_or_else(damaged)
}

/// Make room only by dropping receipts that no client can still wait for.
fn limit(directory: &File) -> Result<(), HostError> {
    let names = read_dir_names(directory.as_fd()).map_err(unusable)?;
    if names.len() < MAX_RECEIPTS {
        return Ok(());
    }
    let mut left = names.len();
    for name in &names {
        let path = Path::new(name);
        let changed = open_beneath(directory.as_fd(), path, OpenMode::read_only())
            .and_then(|file| file.metadata()?.modified())
            .map_err(unusable)?;
        let old = SystemTime::now()
            .duration_since(changed)
            .is_ok_and(|age| age > KEPT);
        if old {
            unlink_at(directory.as_fd(), path).map_err(unusable)?;
            left -= 1;
        }
    }
    if left >= MAX_RECEIPTS {
        return Err(HostError::Busy("Too many controls of chats.".into()));
    }
    Ok(())
}
