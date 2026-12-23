//! The serving node is solely authoritative for the source. It resolves a
//! pinned reader, the source Owner and their exact current read grant before
//! opening any value. A recheck runs the same procedure without sending text.

use std::{future::Future, path::PathBuf, pin::Pin};

use harw_memory::{FactScope, routing::MemoryStorageScope};
use harw_node_listener::internal_probe::{InternalMemoryAdmission, InternalMemoryHandler};
use harw_protocol::internal_probe::memory::{MemoryPage, MemoryRead, Operation};
use harw_session_host::SessionHost;

use super::super::super::check_expiry;
use super::*;

impl State {
    fn source_kind(&self, selector: &RecordSelector) -> Result<Kind, HostError> {
        match self.kind(&selector.space)? {
            MemoryStorageScope::Shared => Ok(Kind::Shared),
            MemoryStorageScope::LegacyFacts(FactScope::Project) => Ok(Kind::Project),
            MemoryStorageScope::LegacyFacts(FactScope::Global) => Ok(Kind::Profile),
            // Publishing a personal space is a separate choice at creation.
            _ => Err(unavailable()),
        }
    }

    pub(super) fn share(
        &mut self,
        context: &Context<'_>,
        selector: RecordSelector,
        offer: Offer,
        expires_at: &str,
        next: NonZeroU64,
    ) -> Result<Outcome, HostError> {
        let context = &context.installed()?;
        if self.namespace.mode != Mode::Hosted
            || context.source_epoch.is_none()
            || !context.catalog.is_active()
            || !offer.valid()
            || self.remote.slots() >= MAX_REMOTE
            || self.remote.issued.values().any(|row| {
                row.ticket.selector == selector
                    && row.ticket.offer == offer
                    && row.ticket.expires_at > context.now
            })
        {
            return Err(unavailable());
        }
        let kind = self.source_kind(&selector)?;
        let (row, value, read, deadline) = self.read_right(context, &selector)?;
        if !value.origins.is_empty() {
            return Err(unavailable());
        }
        let expires_at = expires_at.parse().map_err(|_| unavailable())?;
        check_expiry(context.now, expires_at, deadline)?;
        self.open_body(context, &selector)?;
        let ticket = Ticket {
            offer,
            source_owner: owner(context, &self.namespace)?,
            instance: context.catalog.instance.instance_id.clone(),
            kind,
            selector,
            record_revision: row.revision,
            record_digest: value.digest,
            updated: row.updated,
            read_revision: read.revision,
            grant_revision: next,
            expires_at,
        };
        let id = ticket.id()?.to_string();
        if !ticket.valid() || self.remote.issued.contains_key(&id) {
            return Err(unavailable());
        }
        let details = json!({"ticket_id":id, "ticket":ticket, "shared_with_internal_host":true,
            "cache":false,"onward_sharing":false, "writes":false});
        self.remote.issued.insert(
            id,
            Publish {
                identity: context.identity.clone(),
                ticket,
            },
        );
        Ok(Outcome {
            record_revision: None,
            deadline: expires_at,
            details,
        })
    }

    pub(super) fn release(
        &self,
        context: &Context<'_>,
        request: &MemoryRead,
        permitted: impl Fn(&Offer) -> bool,
    ) -> Result<MemoryPage, HostError> {
        let context = &context.installed()?;
        let issued = self
            .remote
            .issued
            .get(&request.share.to_string())
            .ok_or_else(unavailable)?;
        let ticket = &issued.ticket;
        if self.namespace.mode != Mode::Hosted
            || context.source_epoch.is_none()
            || !context.catalog.is_active()
            || issued.identity != context.identity
            || !ticket.valid()
            || !permitted(&ticket.offer)
            || ticket.offer.consumer()? != request.consumer
            || ticket.id()? != request.share
            || ticket.instance != request.instance
            || ticket.instance != context.catalog.instance.instance_id
            || ticket.source_owner != owner(context, &self.namespace)?
            || self.source_kind(&ticket.selector)? != ticket.kind
            || context.now >= ticket.expires_at
        {
            return Err(HostError::Revoked);
        }
        let (record, value, read, deadline) = self.read_right(context, &ticket.selector)?;
        if !value.origins.is_empty()
            || read.revision != ticket.read_revision
            || ticket.expires_at > deadline
            || ticket.record_revision != record.revision
            || ticket.updated != record.updated
            || ticket.record_digest != value.digest
        {
            return Err(HostError::Revoked);
        }
        let body = self.open_body(context, &ticket.selector)?;
        if !permitted(&ticket.offer) || Timestamp::now() >= ticket.expires_at {
            return Err(HostError::Revoked);
        }
        Ok(MemoryPage {
            request: request.clone(),
            digest: ticket.record_digest,
            expires_at: ticket.expires_at,
            text: (request.operation == Operation::Read).then(|| body.to_string()),
        })
    }
}

#[derive(Clone)]
pub(crate) struct MemorySource {
    home: PathBuf,
    remote: PathBuf,
    device: DeviceId,
    host: SessionHost,
}

impl MemorySource {
    pub(crate) fn new(home: &Path, remote: &Path, device: DeviceId, host: SessionHost) -> Self {
        Self {
            home: home.to_owned(),
            remote: remote.to_owned(),
            device,
            host,
        }
    }

    async fn dispatch(
        self,
        proof: InternalMemoryAdmission,
        request: MemoryRead,
        publish: Box<dyn FnOnce(MemoryPage) -> bool + Send>,
    ) -> Option<()> {
        if !proof.is_live() || self.host.is_draining() {
            return None;
        }
        let target = Target::open(&self.home, &self.device, Some(request.instance.as_str()))
            .await
            .ok()?;
        if target.remote_dir() != self.remote || !proof.is_live() {
            return None;
        }
        tokio::task::spawn_blocking(move || {
            target
                .with_current_work_directory_at_live_epoch(|directory, _, catalog, epoch| {
                    let current = || {
                        proof.is_live()
                            && self.host.epoch() == epoch.get()
                            && !self.host.is_draining()
                            && catalog.is_active()
                            && crate::personal_uia_lifecycle::hosted_here(&self.home, catalog)
                    };
                    if !current() {
                        return Err(HostError::Revoked);
                    }
                    let member = target.member();
                    require_owner(target.remote_dir(), member)?;
                    // The ticket has its own 24 hour limit. Hold the device grant,
                    // because the read grant below it can belong to that grant.
                    let device = live_device_grant(&target)?;
                    let respond = || {
                        let context = Context {
                            home: &self.home,
                            instance: directory,
                            owner: MemoryOwner::Installed { catalog, member },
                            identity: Identity::from_member(member),
                            send: None,
                            device_grant: device
                                .as_ref()
                                .map(|grant| (grant.revision, grant.expires_at)),
                            processor: None,
                            source_epoch: Some(epoch),
                            now: Timestamp::now(),
                        };
                        let namespace = Namespace::new(catalog, member, Mode::Hosted)?;
                        let mut store = store::Store::open(directory, &namespace, false)?;
                        let state = store.read()?;
                        let page = state.release(&context, &request, |offer| {
                            let source = &offer.source;
                            let publication = proof.publication();
                            current()
                                && &offer.reader.node == proof.node_id()
                                && offer.reader.key_fingerprint.as_bytes()
                                    == &proof.key_fingerprint()
                                && &source.identity.node == proof.local_node_id()
                                && source.identity.key_fingerprint.as_bytes()
                                    == &proof.local_key_fingerprint()
                                && source.service == publication.service_id().as_str()
                                && source.locator_generation.get()
                                    == publication.locator_generation().get()
                                && source.locator_digest
                                    == ContentDigest::of(
                                        publication.locator().to_string().as_bytes(),
                                    )
                        })?;
                        store.current()?;
                        require_owner(target.remote_dir(), member)?;
                        if !current() || !page.current(&request) {
                            return Err(HostError::Revoked);
                        }
                        publish(page).then_some(()).ok_or(HostError::Revoked)
                    };
                    match &device {
                        Some(grant) => target.with_current_recall_grant(grant, respond),
                        None => respond(),
                    }
                })
                .ok()
        })
        .await
        .ok()
        .flatten()
    }
}

impl InternalMemoryHandler for MemorySource {
    fn read(
        &self,
        proof: InternalMemoryAdmission,
        command: MemoryRead,
        publish: Box<dyn FnOnce(MemoryPage) -> bool + Send>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let source = self.clone();
        Box::pin(async move {
            let _ = source.dispatch(proof, command, publish).await;
        })
    }
}
