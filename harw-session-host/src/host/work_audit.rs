//! A turn may contribute observations only for its own authenticated creator.
//! Diagnostic contention, disconnects and missing bindings lose observations.

use std::sync::{Arc, Weak};

use harw_tools::executor::WorkAudit;
use harw_types::{ContentDigest, WorkId};

use super::{ClientIdentity, HostInner, Slot, SlotSink, TurnInput};

struct Binding {
    host: Weak<HostInner>,
    slot: Weak<Slot>,
    identity: ClientIdentity,
    since: jiff::Timestamp,
    generation: u32,
    message: String,
}

pub(super) fn bind(sink: &SlotSink, input: &TurnInput) -> Option<WorkAudit> {
    let host = sink.host.upgrade()?;
    if input.session_id != sink.slot.id || host.application_audit.get().is_none() {
        return None;
    }
    let (identity, since) = {
        let entries = host.connections.try_lock().ok()?;
        let entry = entries.get(&input.origin)?;
        if entry.identity.connection != input.origin
            || entry.identity.actor != input.actor
            || entry.identity.principal.kind() != harw_types::PrincipalKind::Human
            || entry.identity.agent.is_some()
            || !entry.granted?.steer
        {
            return None;
        }
        (entry.identity.clone(), entry.since)
    };
    let audit = host
        .scoped_application_audit(identity.tenant.as_ref())
        .for_identity(&identity)
        .for_session(&input.session_id);
    if !audit.enabled() {
        return None;
    }
    let binding = Binding {
        host: sink.host.clone(),
        slot: Arc::downgrade(&sink.slot),
        identity,
        since,
        generation: sink.slot.state.try_lock().ok()?.record.generation,
        message: input.client_msg_id.clone(),
    };
    Some(WorkAudit::new(
        input.session_id.clone(),
        Arc::new(move |work, observation| {
            let _ = binding.observe(&audit, work, observation);
        }),
    ))
}

impl Binding {
    fn observe(
        &self,
        audit: &crate::ApplicationAudit,
        work: &WorkId,
        observation: Option<ContentDigest>,
    ) -> Option<()> {
        let host = self.host.upgrade()?;
        // A once-mounted sink must still belong to a live local service.
        let _mount = host.application_audit.get()?.upgrade()?;
        let slot = self.slot.upgrade()?;
        let slots = host.slots.try_lock().ok()?;
        if !Arc::ptr_eq(slots.get(&slot.id)?, &slot) {
            return None;
        }
        let state = slot.state.try_lock().ok()?;
        let entries = host.connections.try_lock().ok()?;
        let entry = entries.get(&self.identity.connection)?;
        let revoked = host.revoked_connections.try_lock().ok()?;
        let devices = host.revoked_devices.try_lock().ok()?;
        if host.is_draining()
            || state.ephemeral
            || state.parked
            || state.record.state.is_terminal()
            || state.record.session_id != slot.id
            || state.record.host_epoch != host.epoch
            || state.record.generation != self.generation
            || !state.arbiter.is_running()
            || state.arbiter.active_position(&self.message) != Some(0)
            || revoked.contains(&self.identity.connection)
            || self
                .identity
                .device
                .as_ref()
                .is_some_and(|id| devices.contains(id))
            || entry.since != self.since
            || !entry.granted?.steer
            || entry.identity.connection != self.identity.connection
            || entry.identity.actor != self.identity.actor
            || entry.identity.principal != self.identity.principal
        {
            return None;
        }
        // A shared session's submitter need not be its execution identity.
        // Do not attribute a creator's work to a different steering device.
        for identity in [&self.identity, &entry.identity] {
            state
                .record
                .revalidate_creator_execution(identity, identity.principal.tier())
                .ok()?;
        }
        audit.record_work(work.as_str(), observation);
        Some(())
    }
}
