//! Order an Owner host release against connection, host and policy withdrawal.

use std::sync::{Arc, Mutex};

use harw_protocol::{PortError, terminal::TerminalErrorCode as Refusal};
use harw_session_host::{ClientIdentity, SessionHost};
use harw_terminal::OwnerExecutionGate;
use harw_types::PermissionTier;
use tokio::sync::watch;

use crate::{ClientStreamScope, identity::IdentityMapper};

pub(crate) struct OwnerConnection(Arc<Mutex<bool>>);

impl Drop for OwnerConnection {
    fn drop(&mut self) {
        if let Ok(mut live) = self.0.lock() {
            *live = false;
        }
    }
}

fn while_connected<T>(live: &Mutex<bool>, action: impl FnOnce() -> T) -> Option<T> {
    let live = live.lock().ok()?;
    if !*live {
        return None;
    }
    let result = action();
    drop(live);
    Some(result)
}

pub(crate) fn gate(
    host: Arc<SessionHost>,
    identity: ClientIdentity,
    mapper: Arc<dyn IdentityMapper>,
    scope: Arc<ClientStreamScope>,
    closed: watch::Receiver<bool>,
    identity_current: impl Fn(&dyn IdentityMapper, &ClientIdentity) -> bool + Send + Sync + 'static,
) -> (Arc<OwnerExecutionGate>, OwnerConnection) {
    let live = Arc::new(Mutex::new(true));
    let connection = OwnerConnection(Arc::clone(&live));
    let ordered = OwnerExecutionGate::new(
        move |decide| {
            host.with_current_human(&identity, || {
                while_connected(&live, || {
                    let revoked = closed.borrow();
                    if *revoked || identity.principal.tier() != PermissionTier::Owner {
                        return Err(Refusal::Denied);
                    }
                    let mut result = None;
                    mapper
                        .with_human_policy(&mut || {
                            if !identity_current(mapper.as_ref(), &identity) {
                                return Err(PortError::Revoked);
                            }
                            result = Some(decide());
                            Ok(())
                        })
                        .map_err(|_| Refusal::Denied)?;
                    drop(revoked);
                    result.unwrap_or(Err(Refusal::Denied))
                })
                .ok_or(Refusal::Denied)?
            })
            .ok_or(Refusal::Denied)?
        },
        move |release| {
            scope
                .with_live_mutation(&mut *release)
                .ok_or(Refusal::Denied)?
        },
    );
    (Arc::new(ordered), connection)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use super::*;

    #[test]
    fn observed_eof_fences_a_staged_owner_release() {
        let live = Arc::new(Mutex::new(true));
        let connection = OwnerConnection(Arc::clone(&live));
        let (staged, staged_rx) = channel();
        let (attempt, attempt_rx) = channel();
        let (released, released_rx) = channel();
        let worker = std::thread::spawn(move || {
            staged.send(()).expect("staged marker receiver");
            attempt_rx.recv().expect("release attempt signal");
            while_connected(&live, || released.send(()).expect("release receiver"))
        });
        staged_rx.recv().expect("staged process");
        drop(connection);
        attempt.send(()).expect("release attempt receiver");
        assert_eq!(worker.join().expect("release worker"), None);
        assert!(released_rx.try_recv().is_err());
    }
}
