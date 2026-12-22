//! Trusted dedicated Client Onion visits. The transport mounts a policy gate
//! and the actual upgraded socket supplies its ordered retirement gate.

use std::sync::{Arc, OnceLock};

use harw_protocol::{
    PortError,
    channel::{
        AttachmentChunk, AttachmentRead, AttachmentRef, ClientChannel, JobControl, JobEvents,
        JobObservation, JobTable, METHOD_JOB_CONTROL, METHOD_JOB_EVENTS, METHOD_JOB_TABLE,
    },
    session_wire::{CommandRunResult, JobsListParams, MAX_CLIENT_MSG_ID_BYTES},
};
use harw_types::{ContentDigest, PrincipalKind};
use tokio::sync::Semaphore;

use super::{
    ClientIdentity, HostConnection, HostError, HostInner, NEED_OBSERVE, NEED_STEER, SessionHost,
};

type DecisionGate =
    Arc<dyn Fn(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError> + Send + Sync>;

pub(super) static JOB_READS: Semaphore = Semaphore::const_new(4);
static JOB_WRITES: Semaphore = Semaphore::const_new(2);

pub(super) struct Visit {
    pub channel: ClientChannel,
    policy: DecisionGate,
    carrier: OnceLock<DecisionGate>,
}

impl Visit {
    /// A disconnected client, a retired publication and a revoked device all
    /// lose to an already committed transition and prevent a later transition.
    pub(super) fn commit<T>(
        &self,
        host: &HostInner,
        identity: &ClientIdentity,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let carrier = self.carrier.get().ok_or(HostError::Revoked)?;
        let mut operation = Some(effect);
        let mut result = None;
        carrier(&mut || {
            (self.policy)(&mut || {
                let operation = operation.take().ok_or(PortError::Revoked)?;
                result = host.with_current_human(identity, operation);
                result.is_some().then_some(()).ok_or(PortError::Revoked)
            })
        })
        .map_err(|_| HostError::Revoked)?;
        result.ok_or(HostError::Revoked)?
    }
}

impl SessionHost {
    /// Mount after the listener has verified both the accepted Client Onion
    /// stream and the enrolled human's pinned node key. This auxiliary visit
    /// does not register a second interactive Session or approval actor.
    ///
    /// # Errors
    /// Denies an unbound identity, another plane, agent or unknown domain.
    #[doc(hidden)]
    pub fn connect_client_domain(
        &self,
        identity: ClientIdentity,
        channel: ClientChannel,
        policy: DecisionGate,
    ) -> Result<HostConnection, HostError> {
        if channel.domain_route().is_none()
            || identity.zone != harw_types::TrustZone::Remote
            || identity.strength != harw_types::AuthStrength::MutualTls
            || identity.tenant.is_none()
            || identity.agent.is_some()
            || identity.principal.kind() != PrincipalKind::Human
            || identity.device.is_none()
            || identity.authenticated_node.is_none()
            || identity
                .authenticated_key_fingerprint
                .is_none_or(|key| key == [0; 32])
            || !identity.caps.observe
        {
            return Err(HostError::Revoked);
        }
        let mut connection = self.connect_with_presence(identity, false)?;
        connection.client_domain = Some(Arc::new(Visit {
            channel,
            policy,
            carrier: OnceLock::new(),
        }));
        Ok(connection)
    }
}

impl HostConnection {
    pub(super) fn require_decision_visit(&self) -> Result<(), PortError> {
        if self.identity.is_remote()
            && !self
                .client_domain
                .as_ref()
                .is_some_and(|visit| visit.channel == ClientChannel::DodAction)
        {
            return Err(PortError::Denied(
                "a separate DoD decision visit is required".into(),
            ));
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn bind_client_domain_carrier(&self, carrier: DecisionGate) {
        if let Some(visit) = &self.client_domain {
            let _ = visit.carrier.set(carrier);
        }
    }

    /// Check the policy again on the writer side, immediately before delivery.
    #[doc(hidden)]
    pub fn client_domain_current(&self) -> bool {
        self.client_domain.is_none()
            || (self.identity_is_current()
                && !self.host.is_draining()
                && self
                    .transport_admission
                    .as_ref()
                    .is_some_and(|check| check()))
    }

    fn visit(&self, channel: ClientChannel) -> Result<&Arc<Visit>, HostError> {
        self.granted()?;
        self.client_domain
            .as_ref()
            .filter(|v| {
                v.channel == channel && v.carrier.get().is_some() && self.client_domain_current()
            })
            .ok_or(HostError::Revoked)
    }

    pub(super) fn audience(&self) -> Result<ContentDigest, HostError> {
        let actor = &self.identity;
        let scope = serde_json::to_vec(&(
            "harw.client-domain.recipient/v1",
            actor.principal.id(),
            &actor.actor,
            &actor.tenant,
            &actor.device,
            &actor.authenticated_node,
            actor.authenticated_key_fingerprint,
            actor.principal.tier(),
            actor.caps,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(ContentDigest::of(&scope))
    }

    pub(super) async fn read_attachment_inner(
        &self,
        input: AttachmentRead,
    ) -> Result<AttachmentChunk, HostError> {
        self.visit(ClientChannel::Attachments)?;
        let source = &input.source;
        let slot = self.observed_slot(&source.session_id)?;
        let generation = slot.lock()?.record.generation;
        let audience = self.audience()?;
        if input
            .expected
            .as_ref()
            .map_or(source.offset != 0, |pinned| {
                !pinned.matches(source)
                    || pinned.audience != audience
                    || pinned.generation != generation
            })
        {
            return Err(HostError::Revoked);
        }
        // session_file_read resolves the canonical message, not a file ID
        // supplied by the caller, and verifies its snapshot again after I/O.
        let (chunk, sequence, origin) = self.read_occurrence(source.clone()).await?;
        self.visit(ClientChannel::Attachments)?;
        let reference = AttachmentRef {
            session_id: source.session_id.clone(),
            generation,
            sequence,
            origin,
            item_id: source.item_id.clone(),
            attachment_index: source.attachment_index,
            file: chunk.file,
            audience,
        };
        if !reference.matches(source)
            || self
                .observed_slot(&source.session_id)?
                .lock()?
                .record
                .generation
                != generation
            || input
                .expected
                .as_ref()
                .is_some_and(|pinned| pinned != &reference)
        {
            return Err(HostError::Revoked);
        }
        Ok(AttachmentChunk {
            reference,
            offset: chunk.offset,
            data_b64: chunk.data_b64,
        })
    }

    pub(super) async fn job_table_inner(
        &self,
        input: JobsListParams,
    ) -> Result<JobTable, HostError> {
        self.visit(ClientChannel::JobEvents)?;
        if input.states.len() > 16 || input.states.iter().any(|state| state.len() > 32) {
            return Err(HostError::Protocol("invalid jobs filter".into()));
        }
        let (backend, tenant) = self.overview_admit(METHOD_JOB_TABLE, NEED_OBSERVE)?;
        let ledgers = self.job_ledgers()?;
        let backend = Arc::clone(backend);
        let audience = self.audience()?;
        let result = run(&JOB_READS, move || {
            backend
                .jobs_view(ledgers)
                .job_table(tenant.as_ref(), &input, audience)
                .map(|seen| seen.answer)
        })
        .await?;
        self.visit(ClientChannel::JobEvents)?;
        if self.job_ledgers()? != ledgers {
            return Err(HostError::Revoked);
        }
        Ok(result)
    }

    pub(super) async fn job_events_inner(
        &self,
        input: JobEvents,
    ) -> Result<JobObservation, HostError> {
        self.visit(ClientChannel::JobEvents)?;
        let (backend, tenant) = self.overview_admit(METHOD_JOB_EVENTS, NEED_OBSERVE)?;
        let ledgers = self.job_ledgers()?;
        let backend = Arc::clone(backend);
        let audience = self.audience()?;
        let result = run(&JOB_READS, move || {
            backend
                .jobs_view(ledgers)
                .job_events(tenant.as_ref(), audience, &input)
        })
        .await?;
        self.visit(ClientChannel::JobEvents)?;
        if self.job_ledgers()? != ledgers {
            return Err(HostError::Revoked);
        }
        Ok(result)
    }

    pub(super) async fn job_control_inner(
        &self,
        input: JobControl,
    ) -> Result<CommandRunResult, HostError> {
        let visit = Arc::clone(self.visit(ClientChannel::JobControl)?);
        if input.client_msg_id.trim().is_empty()
            || input.client_msg_id.len() > MAX_CLIENT_MSG_ID_BYTES
            || input.client_msg_id.chars().any(char::is_control)
        {
            return Err(HostError::Protocol("invalid job decision ID".into()));
        }
        let (backend, tenant) = self.overview_admit(METHOD_JOB_CONTROL, NEED_STEER)?;
        let ledgers = self.job_ledgers()?;
        let backend = Arc::clone(backend);
        let audience = self.audience()?;
        let host = Arc::clone(&self.host);
        let identity = self.identity.clone();
        let result = run(&JOB_WRITES, move || {
            visit.commit(&host, &identity, || {
                backend.jobs_view(ledgers).job_control(
                    tenant.as_ref(),
                    audience,
                    &identity.actor,
                    &input,
                )
            })
        })
        .await?;
        self.visit(ClientChannel::JobControl)?;
        Ok(result)
    }
}

pub(super) async fn run<T: Send + 'static>(
    slots: &'static Semaphore,
    op: impl FnOnce() -> Result<T, HostError> + Send + 'static,
) -> Result<T, HostError> {
    let permit = slots
        .try_acquire()
        .map_err(|_| HostError::Busy("job channel busy".into()))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        op()
    })
    .await
    .map_err(|_| HostError::Storage("job channel unavailable".into()))?
}
