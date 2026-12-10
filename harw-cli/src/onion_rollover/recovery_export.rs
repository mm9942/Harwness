use std::ffi::OsStr;
use std::os::fd::AsFd;
use std::path::Path;

use harw_fsutil::{AtomicWriteOptions, AtomicWriteOutcome, write_atomic_at_with_outcome};
use harw_protocol::onion_rollover::{
    HandoverState, RolloverPlane, RouteScope, SignedDecision, SignedOffer, VERSION,
};
use serde::Serialize;

use super::{PrivateDirectory, Result, store::View};

const MAX_RECOVERY_BUNDLE_BYTES: usize = 2 * 1024 * 1024;

/// Local projection from the authenticated controller's completed journal.
pub(super) struct RecoveryExport {
    directory: PrivateDirectory,
    file_name: String,
    scope: RouteScope,
}

#[derive(Serialize)]
struct Bundle<'a> {
    version: u16,
    transitions: Vec<Transition<'a>>,
}

#[derive(Serialize)]
struct Transition<'a> {
    offer: &'a SignedOffer,
    decision: &'a SignedDecision,
}

impl RecoveryExport {
    pub(super) fn open(path: &Path, scope: &RouteScope) -> Result<Self> {
        if scope.plane != RolloverPlane::Client {
            return Err("recovery export requires a Client rollover scope");
        }
        let commitment = scope.commitment().map_err(|_| "invalid recovery export scope")?;
        Ok(Self {
            directory: PrivateDirectory::open(path)?,
            file_name: format!("client-recovery-{}.json", blake3::Hash::from_bytes(commitment)),
            scope: scope.clone(),
        })
    }

    pub(super) fn publish(&self, view: &View) -> Result<()> {
        write_bundle(&self.directory, &self.file_name, &self.scope, &view.completed)
    }
}

/// Project the signed history already verified by the exact journal owner.
pub(super) fn write_bundle(
    directory: &PrivateDirectory,
    name: &str,
    scope: &RouteScope,
    completed: &[HandoverState],
) -> Result<()> {
    if completed.is_empty() {
        return Ok(());
    }
    let transitions = completed.iter().map(|state| {
        if &state.offer.offer.scope != scope {
            return Err("recovery export transition differs from enrolled scope");
        }
        let decision = state.decision.as_ref().ok_or("recovery export transition has no decision")?;
        Ok(Transition { offer: &state.offer, decision })
    }).collect::<Result<Vec<_>>>()?;
    let bytes = serde_json::to_vec(&Bundle { version: VERSION, transitions })
        .map_err(|_| "could not encode rollover recovery export")?;
    if bytes.len() > MAX_RECOVERY_BUNDLE_BYTES {
        return Err("rollover recovery export is oversized");
    }
    directory.still_owned()?;
    directory.file(name)?;
    match write_atomic_at_with_outcome(
        directory.dir.as_fd(),
        OsStr::new(name),
        &bytes,
        AtomicWriteOptions::private(),
    ) {
        Ok(AtomicWriteOutcome::Committed) => Ok(()),
        _ => Err("rollover recovery export durability could not be confirmed"),
    }
}
