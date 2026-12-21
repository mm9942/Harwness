//! Local nonblocking projection for an explicitly granted ordinary session.
//! No transcript, title, child output or approval content crosses this API.

use harw_protocol::{HostedState, endpoint::DiagnosticStage};
use harw_types::{AuthStrength, IngressSurface, PrincipalKind, SessionId, TrustZone};

use super::SessionHost;
use crate::{membership::VerifiedUserMembership, record::CreatorExecutionBinding};

/// A process-local sample. The live position only detects change and may
/// not be exported to viewers or confused with a diagnostic event cursor.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointSessionSample {
    pub state: HostedState,
    pub attached: bool,
    pub live_position: u32,
    pub progress: Option<DiagnosticStage>,
}

impl SessionHost {
    /// Sample only a live fresh human session of this exact creator device.
    /// Callers must also hold a separate diagnostic grant and revalidate the
    /// authenticated membership and route at delivery. This is observation
    /// only. It never loads an inactive session or creates an attachment.
    #[must_use]
    pub fn endpoint_session_sample(
        &self,
        viewer: &VerifiedUserMembership,
        id: &SessionId,
        trace: bool,
    ) -> Option<EndpointSessionSample> {
        if self.is_draining() {
            return None;
        }
        let slot = self.inner.slots.try_lock().ok()?.get(id)?.clone();
        let state = slot.state.try_lock().ok()?;
        let record = &state.record;
        let binding = CreatorExecutionBinding {
            kind: PrincipalKind::Human,
            surface: IngressSurface::Gateway,
            device: Some(viewer.device.clone()),
            authenticated_node: Some(viewer.node.clone()),
            authenticated_key_fingerprint: Some(viewer.key_fingerprint),
            zone: TrustZone::Remote,
            strength: AuthStrength::MutualTls,
        };
        if state.ephemeral
            || record.session_id != *id
            || !record.fresh_human_origin
            || record.owner_agent.is_some()
            || record.state.is_terminal()
            || record.owner_principal != format!("device:{}", viewer.device.as_str())
            || record.tenant.as_ref() != Some(&viewer.tenant)
            || record.creator_execution.as_ref()?.binding.as_ref() != Some(&binding)
            || record.host_epoch != self.epoch()
        {
            return None;
        }
        Some(EndpointSessionSample {
            state: record.state.clone(),
            attached: state
                .attachments
                .iter()
                .any(|entry| !entry.queue.is_closed()),
            live_position: if trace { state.ring.next_index() } else { 0 },
            progress: if trace {
                state.ring.diagnostic_progress()
            } else {
                None
            },
        })
    }
}
