//! Mounted only on the opt-in Internal service. No route accepts a path,
//! task, recipient approval, grant or target work identity from a caller.
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
};

use harw_node_listener::internal_probe::{InternalPeerWorkAdmission, InternalPeerWorkHandler};
use harw_plan_bridge::team_contribution::TeamError;
use harw_protocol::internal_probe::peer_work::{Action, Command, Receipt};
use harw_session_host::SessionHost;
use harw_types::{ContentDigest, DeviceId};

use super::super::Target;
use super::{Side, authority::with_owner, grant::Grant, jobs};

#[derive(Clone)]
pub(crate) struct Receiver {
    home: PathBuf,
    remote: PathBuf,
    device: DeviceId,
    host: SessionHost,
}

fn authenticated(admission: &InternalPeerWorkAdmission, grant: &Grant) -> bool {
    let source = &grant.source;
    let destination = &grant.destination;
    let published = admission.publication();
    admission.is_live()
        && admission.node_id() == &source.node
        && admission.key_fingerprint() == *source.key_fingerprint.as_bytes()
        && admission.local_node_id() == &destination.identity.node
        && admission.local_key_fingerprint() == *destination.identity.key_fingerprint.as_bytes()
        && published.service_id().as_str() == destination.service
        && published.locator_generation().get() == destination.locator_generation.get()
        && ContentDigest::of(published.locator().to_string().as_bytes())
            == destination.locator_digest
}

impl Receiver {
    pub(crate) fn new(home: &Path, remote: &Path, device: DeviceId, host: SessionHost) -> Self {
        Self {
            home: home.to_owned(),
            remote: remote.to_owned(),
            device,
            host,
        }
    }

    async fn dispatch(self, proof: InternalPeerWorkAdmission, command: Command) -> Option<Receipt> {
        if !proof.is_live() || self.host.is_draining() {
            return None;
        }
        let target = Target::open(
            &self.home,
            &self.device,
            Some(command.ticket.recipient.as_str()),
        )
        .await
        .ok()?;
        if target.remote_dir() != self.remote || !proof.is_live() {
            return None;
        }
        tokio::task::spawn_blocking(move || {
            with_owner(
                &self.home,
                &target,
                Some(&self.host),
                false,
                false,
                |owner, journal| {
                    let index = journal.index(&command.ticket, Side::Recipient)?;
                    let entry = journal.entry(index)?;
                    let fresh = matches!(command.operation, Action::Admit | Action::Execute { .. });
                    owner.check(entry, fresh)?;
                    owner.check_new_work(entry, command.operation)?;
                    let grant = entry.grant.clone();
                    let current = || {
                        owner.permits(&grant, Side::Recipient, fresh)
                            && authenticated(&proof, &grant)
                            && !self.host.is_draining()
                    };
                    if !current() {
                        return Err(TeamError::Denied);
                    }
                    let receipt = jobs::handle(journal, index, command.operation, None, &current)?;
                    if !current() || !receipt.matches(&command) {
                        return Err(TeamError::Denied);
                    }
                    Ok(receipt)
                },
            )
            .ok()
        })
        .await
        .ok()
        .flatten()
    }
}

impl InternalPeerWorkHandler for Receiver {
    fn handle(
        &self,
        admission: InternalPeerWorkAdmission,
        command: Command,
    ) -> Pin<Box<dyn Future<Output = Option<Receipt>> + Send + '_>> {
        Box::pin(self.clone().dispatch(admission, command))
    }
}
