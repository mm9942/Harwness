use std::ffi::OsStr;
use std::os::fd::AsFd;
use std::path::Path;

use harw_fsutil::{AtomicWriteOptions, AtomicWriteOutcome, write_atomic_at_with_outcome};
use harw_protocol::onion_rollover::{HandoverState, RolloverPlane, RouteScope};
use harw_session_remote::rollover::RecoveryBundle;

use super::{PrivateDirectory, Result, store::View};

/// Local projection from the authenticated controller's completed journal.
pub(super) struct RecoveryExport {
    directory: PrivateDirectory,
    file_name: String,
    scope: RouteScope,
}

impl RecoveryExport {
    pub(super) fn open(path: &Path, scope: &RouteScope) -> Result<Self> {
        if scope.plane != RolloverPlane::Client {
            return Err("recovery export requires a Client rollover scope");
        }
        let commitment = scope
            .commitment()
            .map_err(|_| "invalid recovery export scope")?;
        Ok(Self {
            directory: PrivateDirectory::open(path)?,
            file_name: format!(
                "client-recovery-{}.json",
                blake3::Hash::from_bytes(commitment)
            ),
            scope: scope.clone(),
        })
    }

    pub(super) fn publish(&self, view: &View) -> Result<()> {
        write_bundle(
            &self.directory,
            &self.file_name,
            &self.scope,
            &view.completed,
        )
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
    let transitions = completed
        .iter()
        .map(|state| {
            if &state.offer.offer.scope != scope {
                return Err("recovery export transition differs from enrolled scope");
            }
            let decision = state
                .decision
                .as_ref()
                .ok_or("recovery export transition has no decision")?;
            Ok((state.offer.clone(), decision.clone()))
        })
        .collect::<Result<Vec<_>>>()?;
    let bytes = RecoveryBundle::to_json(&transitions)
        .map_err(|_| "could not encode rollover recovery export")?;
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
