//! A staged file is resumable by the original participant in the same
//! generation. Once attached, the canonical message governs readership.
use std::sync::Arc;

use harw_types::{ContentDigest, SessionId};

use super::super::{
    ClientIdentity, HostConnection, HostError, HostInner, HostedState, Slot, client_domains::Visit,
};

pub(super) struct Upload {
    pub(super) binding: Option<ContentDigest>,
    live: Option<Live>,
}

struct Live {
    visit: Option<Arc<Visit>>,
    slot: Arc<Slot>,
    generation: u32,
    identity: ClientIdentity,
    host: Arc<HostInner>,
}

impl Upload {
    pub(super) fn new(
        connection: &HostConnection,
        slot: &Arc<Slot>,
        generation: u32,
    ) -> Result<Self, HostError> {
        Ok(Self {
            binding: connection.upload_binding(&slot.id, generation)?,
            live: Some(Live {
                visit: connection.client_domain.clone(),
                slot: Arc::clone(slot),
                generation,
                identity: connection.identity.clone(),
                host: Arc::clone(&connection.host),
            }),
        })
    }

    #[cfg(test)]
    pub(super) fn standalone(binding: Option<ContentDigest>) -> Self {
        Self {
            binding,
            live: None,
        }
    }

    pub(super) fn check(&self, binding: Option<ContentDigest>) -> Result<(), HostError> {
        if self.binding == binding {
            Ok(())
        } else {
            Err(HostError::NotFound)
        }
    }

    /// The caller already holds the tenant's file lock. Never block on a
    /// session or hold the admission gates over a scan or digest calculation.
    pub(super) fn commit<T>(
        &self,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let Some(live) = &self.live else {
            return effect();
        };
        let publish = || {
            let state = live
                .slot
                .state
                .try_lock()
                .map_err(|_| HostError::Busy("session files are busy".into()))?;
            if live.host.is_draining()
                || state.ephemeral
                || state.record.generation != live.generation
                || matches!(
                    state.record.state,
                    HostedState::Closed | HostedState::Interrupted
                )
            {
                return Err(HostError::Revoked);
            }
            effect()
        };
        match &live.visit {
            Some(visit) => visit.commit(&live.host, &live.identity, publish),
            None if live.host.is_revoked(&live.identity) => Err(HostError::Revoked),
            None => publish(),
        }
    }
}

impl HostConnection {
    pub(in crate::host) fn upload_binding(
        &self,
        session: &SessionId,
        generation: u32,
    ) -> Result<Option<ContentDigest>, HostError> {
        if !self.identity.is_remote() {
            return Ok(None);
        }
        let bytes = serde_json::to_vec(&(
            "harw.session-attachment.owner/v1",
            self.audience()?,
            session,
            generation,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(Some(ContentDigest::of(&bytes)))
    }
}
