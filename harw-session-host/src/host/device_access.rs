//! Admission of device access requests. This module stores nothing and grants
//! nothing: the installed composition owns the request list and its effects.
//!
//! The host decides who is calling, whether the caller may decide, and whether
//! a change may be written at this very moment. It never repeats a call.

use std::cell::Cell;
use std::sync::{Arc, atomic::Ordering};

use harw_protocol::{
    ClientCaps, PortError,
    device_access::{Command, OUTCOME_UNKNOWN, Reply, Row},
};
use harw_types::{PermissionTier, PrincipalKind};
use tokio::sync::Semaphore;

use super::{ClientIdentity, HostConnection, HostError, HostInner, SessionHost};

/// Provider calls that may run at once per host.
const WORKERS: usize = 4;

/// Runs one short write while the caller is still admitted.
///
/// Lock order: first the host's human-decision guard, then the request-list
/// lock, never the reverse. That guard is global, so only the short list write
/// belongs inside, never a role or permission write. A write that may have
/// changed anything despite its error must answer `Storage` or `Driver`.
pub type Commit<'a> =
    &'a dyn Fn(&mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError>;

/// The authenticated device behind one call.
pub struct Caller {
    pub identity: ClientIdentity,
    /// Tier Owner with the approve capability on this connection.
    pub owner: bool,
}

/// The composition that owns the request list. It runs on a blocking worker.
pub trait DeviceAccessProvider: Send + Sync + 'static {
    /// Answer one validated command.
    ///
    /// The subject of an `Ask` is `caller.identity`, never a value from the
    /// request. Without `caller.owner` only rows of `caller.identity` may be
    /// returned, and a foreign ID is `NotFound`. Call `commit` while holding
    /// none of your own locks. A read must not call it.
    ///
    /// # Errors
    /// Refuses unknown, stale and inadmissible requests, and reports storage
    /// failures.
    fn call(
        &self,
        caller: &Caller,
        command: Command,
        commit: Commit<'_>,
    ) -> Result<Reply, HostError>;
}

pub(super) struct Installed {
    provider: Arc<dyn DeviceAccessProvider>,
    workers: Arc<Semaphore>,
}

impl SessionHost {
    /// Install the request list once, before admitting clients. Without it the
    /// feature is never offered.
    ///
    /// # Errors
    /// Returns an error if already installed.
    pub fn install_device_access(
        &self,
        provider: Arc<dyn DeviceAccessProvider>,
    ) -> Result<(), HostError> {
        self.inner
            .device_access
            .set(Installed {
                provider,
                workers: Arc::new(Semaphore::new(WORKERS)),
            })
            .map_err(|_| HostError::Protocol("device access already installed".into()))
    }
}

fn unknown_outcome() -> PortError {
    PortError::Busy(OUTCOME_UNKNOWN.into())
}

fn may_decide(identity: &ClientIdentity, granted: ClientCaps) -> bool {
    identity.principal.tier() == PermissionTier::Owner && identity.caps.approve && granted.approve
}

impl HostInner {
    /// Run `write` once under the human-decision guard, for a connection that
    /// is still the authenticated one. `written` stays false only when nothing
    /// can have changed.
    fn commit_device_access(
        &self,
        identity: &ClientIdentity,
        needs_owner: bool,
        written: &Cell<bool>,
        write: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        self.with_current_human(identity, || {
            {
                let connections = self
                    .connections
                    .lock()
                    .map_err(|_| HostError::Storage("connection table poisoned".into()))?;
                let entry = connections
                    .get(&identity.connection)
                    .filter(|entry| {
                        let now = &entry.identity;
                        now.principal == identity.principal
                            && now.tenant == identity.tenant
                            && now.device == identity.device
                            && now.authenticated_node == identity.authenticated_node
                            && now.authenticated_key_fingerprint
                                == identity.authenticated_key_fingerprint
                    })
                    .ok_or(HostError::Revoked)?;
                let granted = entry.granted.ok_or(HostError::Revoked)?;
                if needs_owner && !may_decide(&entry.identity, granted) {
                    return Err(HostError::Denied("an owner device must decide".into()));
                }
            }
            let result = write();
            if matches!(
                result,
                Ok(()) | Err(HostError::Storage(_) | HostError::Driver(_))
            ) {
                written.set(true);
            }
            result
        })
        .unwrap_or_else(|| {
            if self.is_draining() && !self.is_revoked(identity) {
                Err(HostError::Busy("gateway is draining".into()))
            } else {
                Err(HostError::Revoked)
            }
        })
    }
}

impl HostConnection {
    /// Whether hello may grant the feature. Takes the caps as a parameter
    /// because hello holds the `granted` lock while it filters the features.
    pub(super) fn device_access_available(&self, caps: ClientCaps) -> bool {
        let identity = &self.identity;
        let managed_status = self
            .direct_owner_status
            .as_ref()
            .is_some_and(|binding| binding.managed_stamp().is_some());
        self.host.device_access.get().is_some()
            && caps.observe
            && self.ordinary_presence
            && self.client_domain.is_none()
            && !managed_status
            && identity.principal.kind() == PrincipalKind::Human
            && identity.agent.is_none()
            && identity.device.is_some()
            && identity.authenticated_node.is_some()
            && identity
                .authenticated_key_fingerprint
                .is_some_and(|key| key != [0; 32])
    }

    pub(super) async fn run_device_access(&self, command: Command) -> Result<Reply, PortError> {
        let caps = self.granted()?;
        let unavailable = || PortError::Denied("device access not negotiated".into());
        if !self.device_access.load(Ordering::Acquire) || !self.device_access_available(caps) {
            return Err(unavailable());
        }
        let installed = self.host.device_access.get().ok_or_else(unavailable)?;
        command.validate()?;
        let owner = may_decide(&self.identity, caps);
        let needs_owner = command.needs_owner();
        if needs_owner && !owner {
            return Err(PortError::Denied("an owner device must decide".into()));
        }
        let writes = command.writes();
        let permit = Arc::clone(&installed.workers)
            .try_acquire_owned()
            .map_err(|_| PortError::Busy("device access is busy".into()))?;
        let provider = Arc::clone(&installed.provider);
        let host = Arc::clone(&self.host);
        let admission = self.transport_admission.clone();
        let caller = Caller {
            identity: self.identity.clone(),
            owner,
        };
        let asked = command.clone();
        let (result, written) = tokio::task::spawn_blocking(move || {
            // A cancelled caller does not free capacity of a running call.
            let _permit = permit;
            let written = Cell::new(false);
            let result = provider.call(&caller, command, &|write| {
                if !writes {
                    return Err(HostError::Denied("a read cannot change anything".into()));
                }
                // Never consult the transport while holding the decision guard.
                if admission.as_ref().is_some_and(|current| !current()) {
                    return Err(HostError::Busy("listener is draining".into()));
                }
                host.commit_device_access(&caller.identity, needs_owner, &written, write)
            });
            (result, written.get())
        })
        .await
        .map_err(|_| unknown_outcome())?;
        // From here on a refusal must not hide a change that may exist.
        let settle = |error: PortError| if written { unknown_outcome() } else { error };
        let reply = result.map_err(|error| settle(error.into()))?;
        self.granted().map_err(|error| match error {
            HostError::Revoked => PortError::Revoked,
            error => settle(error.into()),
        })?;
        reply
            .validate_for(&asked)
            .and_then(|()| self.check_device_access_visible(owner, &asked, &reply))
            .map_err(|error| match error {
                PortError::NotFound => PortError::NotFound,
                _ => settle(PortError::Transport("host error".into())),
            })?;
        Ok(reply)
    }

    /// A provider mistake must not show one device the requests of another.
    fn check_device_access_visible(
        &self,
        owner: bool,
        command: &Command,
        reply: &Reply,
    ) -> Result<(), PortError> {
        let own = |row: &Row| {
            self.identity.device.as_ref() == Some(&row.subject.device)
                && self.identity.authenticated_node.as_ref() == Some(&row.subject.node)
        };
        let visible = match reply {
            Reply::Page(page) => page.owner == owner && (owner || page.rows.iter().all(own)),
            Reply::Row { row, profile } => {
                if !owner && matches!(command, Command::Get { .. }) && !own(row) {
                    return Err(PortError::NotFound);
                }
                (owner || profile.is_none())
                    && (own(row) || (owner && !matches!(command, Command::Ask(_))))
            }
            Reply::Reviewed { .. } => owner,
        };
        if visible {
            Ok(())
        } else {
            Err(PortError::Transport("host error".into()))
        }
    }
}

#[cfg(test)]
mod tests;
