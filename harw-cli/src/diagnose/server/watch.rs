//! Local exchange between the gateway and the operator of one open grant.
//! The gateway reports counts and remaining seconds only. The operator can
//! end running captures. Neither direction can create or widen access.

use std::{
    fs::File,
    os::{fd::AsFd, unix::fs::FileExt},
    path::Path,
};

use harw_fsutil::{OpenMode, open_beneath};
use harw_protocol::endpoint::CapturePurpose;
use harw_types::DeviceId;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::grant::{Grant, Held, held, valid_file};

const LIMIT: usize = 4096;
const READS: usize = 3;

/// Both files bind to one grant within one gateway generation. Anything left
/// behind by an earlier grant or process never matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    revision: u64,
    runtime_epoch: u64,
}

impl Scope {
    pub(super) fn of(grant: &Grant) -> Self {
        Self {
            revision: grant.revision,
            runtime_epoch: grant.runtime_epoch,
        }
    }
}

/// Actual state of the gateway projection, in remaining seconds per lease.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct View {
    pub scope: Scope,
    /// Latest local stop request that has been applied.
    pub stopped: u64,
    pub captures: Vec<u16>,
    pub subscriptions: Vec<u16>,
    /// Distinct purposes of the running captures. `None` stands for a capture
    /// whose viewer did not state one.
    #[serde(default)]
    pub purposes: Vec<Option<CapturePurpose>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StopRequest {
    scope: Scope,
    stop: u64,
}

fn name(device: &DeviceId, kind: &str) -> String {
    format!(
        ".diagnose-{}.{kind}",
        blake3::hash(device.as_str().as_bytes()).to_hex()
    )
}

fn open(dir: &File, name: &str) -> Option<File> {
    let path = Path::new(name);
    let mode = OpenMode {
        create: true,
        ..OpenMode::read_write()
    };
    let file = open_beneath(dir.as_fd(), path, mode).ok()?;
    valid_file(dir, path, &file).ok()?.then_some(file)
}

/// The checksum lets a reader reject a concurrent, half-finished update.
fn store(file: &File, value: &impl Serialize) -> Option<()> {
    let body = serde_json::to_string(value).ok()?;
    let text = format!("{}\n{body}", blake3::hash(body.as_bytes()).to_hex());
    if text.len() > LIMIT {
        return None;
    }
    file.write_all_at(text.as_bytes(), 0).ok()?;
    file.set_len(u64::try_from(text.len()).ok()?).ok()
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let (checksum, body) = std::str::from_utf8(bytes).ok()?.split_once('\n')?;
    if blake3::hash(body.as_bytes()).to_hex().as_str() != checksum {
        return None;
    }
    serde_json::from_str(body).ok()
}

/// With `live`, only a file still locked by its writer counts.
fn load<T: DeserializeOwned>(dir: &File, name: &str, live: bool) -> Option<T> {
    let path = Path::new(name);
    let file = open_beneath(dir.as_fd(), path, OpenMode::read_only()).ok()?;
    if !valid_file(dir, path, &file).ok()? || live && !held(&file) {
        return None;
    }
    let mut bytes = [0; LIMIT];
    let value = (0..READS).find_map(|_| {
        let length = file.read_at(&mut bytes, 0).ok()?;
        decode(&bytes[..length])
    })?;
    (!live || held(&file)).then_some(value)
}

impl View {
    /// `None` means the state is unknown, not that nothing is running.
    pub(super) fn read(dir: &File, grant: &Grant) -> Option<Self> {
        load::<Self>(dir, &name(&grant.viewer.device, "state"), true)
            .filter(|view| view.scope == Scope::of(grant))
    }
}

/// Gateway side. The held lock marks the reported state as current. It ends
/// with the grant record or the process.
#[derive(Default)]
pub(super) struct Publisher(Option<(Held, View)>);

impl Publisher {
    pub(super) fn publish(&mut self, dir: &File, device: &DeviceId, view: View) {
        if self.0.as_ref().is_some_and(|(_, last)| last == &view) {
            return;
        }
        let file = match self.0.take() {
            Some((file, _)) => Some(file),
            None => open(dir, &name(device, "state"))
                .filter(|file| file.try_lock().is_ok())
                .map(Held),
        };
        // An unwritable file is released, so the operator sees an unknown
        // state instead of an outdated one.
        self.0 = file
            .filter(|file| store(&file.0, &view).is_some())
            .map(|file| (file, view));
    }
}

/// Gateway side: the latest local stop request for exactly this grant.
pub(super) fn stop_request(dir: &File, grant: &Grant) -> Option<u64> {
    load::<StopRequest>(dir, &name(&grant.viewer.device, "stop"), false)
        .filter(|request| request.scope == Scope::of(grant))
        .map(|request| request.stop)
}

/// Operator side. Requests are numbered so that the gateway can confirm them.
#[derive(Default)]
pub(super) struct Control {
    file: Option<Held>,
    request: u64,
}

impl Control {
    pub(super) fn stop(&mut self, dir: &File, grant: &Grant) -> Option<u64> {
        if self.file.is_none() {
            self.file = open(dir, &name(&grant.viewer.device, "stop")).map(Held);
        }
        let stop = self.request.checked_add(1)?;
        let scope = Scope::of(grant);
        store(&self.file.as_ref()?.0, &StopRequest { scope, stop })?;
        self.request = stop;
        Some(stop)
    }
}
