//! Mounted only on the opt-in Internal service. No route accepts a path,
//! task, recipient approval, grant or target work identity from a caller.
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
};

use harw_node_listener::internal_probe::{InternalPeerWorkAdmission, InternalPeerWorkHandler};
use harw_plan_bridge::team_contribution::TeamError;
use harw_protocol::internal_probe::peer_work::{
    Action, Command, Receipt, State, assistant_commitment,
};
use harw_session_host::SessionHost;
use harw_types::{ContentDigest, DeviceId};
use jiff::Timestamp;

use super::super::Target;
use super::{Side, authority::with_owner, grant::Grant, jobs, work, worker};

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
        // Read per request, so that a change of the operator applies at once.
        let accept = match &command.terms {
            Some(_) => crate::session_listener::peer_accept(&self.device)
                .await
                .ok()?,
            None => Vec::new(),
        };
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
        let offered = command.operation == Action::Admit && command.terms.is_some();
        if let Some(terms) = command.terms.as_deref().filter(|_| offered) {
            // No grant can approve such an ancestry, so there is no entry to
            // look for and nothing to reserve.
            let recipient = assistant_commitment(&target.record().instance).ok()?;
            if let Some(reason) = terms.refusal(&recipient) {
                return Receipt::new(command.ticket, State::Declined { reason }).ok();
            }
        }
        tokio::task::spawn_blocking(move || {
            let receipt = with_owner(
                &self.home,
                &target,
                Some(&self.host),
                false,
                false,
                |owner, journal| {
                    let index = journal.index(&command.ticket, Side::Recipient)?;
                    let entry = journal.entry(index)?;
                    // The terms in a request are only a claim. The approved
                    // grant decides.
                    if command.terms.as_deref() != entry.grant.terms()?.as_ref() {
                        return Err(TeamError::Denied);
                    }
                    let fresh = matches!(command.operation, Action::Admit | Action::Execute { .. });
                    owner.check(entry, fresh)?;
                    if !offered {
                        owner.check_new_work(entry, command.operation)?;
                    }
                    let grant = entry.grant.clone();
                    let current = || {
                        owner.permits(&grant, Side::Recipient, fresh)
                            && authenticated(&proof, &grant)
                            && !self.host.is_draining()
                    };
                    if !current() {
                        return Err(TeamError::Denied);
                    }
                    let receipt = if offered {
                        let entry = accept.iter().find(|entry| {
                            entry.assistant == command.ticket.recipient
                                && grant.work().is_some_and(|spec| spec.kind == entry.purpose)
                        });
                        let has_model = target.record().model_route.is_some();
                        work::offer(journal, index, entry, owner.paused(), has_model, &current)?
                    } else {
                        jobs::handle(journal, index, command.operation, None, &current)?
                    };
                    if !current() || !receipt.matches(&command) {
                        return Err(TeamError::Denied);
                    }
                    Ok(receipt)
                },
            )
            .ok()?;
            // Every lock is released here. A job that is still ready has not
            // started, so a repeated request may start its worker again. After
            // the deadline no worker could claim it any more.
            let startable = command
                .terms
                .as_deref()
                .is_some_and(|terms| Timestamp::now() < terms.deadline);
            if offered && startable && receipt.status == State::Reserved {
                worker::launch(
                    &self.home,
                    target.profile_name(),
                    &self.device,
                    &receipt.ticket.recipient,
                    &receipt.ticket.work_id,
                );
            }
            Some(receipt)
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
