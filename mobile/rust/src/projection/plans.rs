//! Read-only observations from the current authorized session stream.
//! No tool arguments, personal review data or inferred board state.
use harw_protocol::session_projection::PlanUpdateV1;
use harw_protocol::session_wire::{AttachAck, Cursor, FrameEnvelope, HostedState};
use harw_types::SessionId;

use crate::MobileSessionPlanUpdate;

// Keep high water marks for admitted IDs. A flood of child plans cannot
// evict a root revision and let a later replay move it backwards.
const MAX_PER_ORIGIN: usize = 16;

#[derive(Default)]
pub(super) struct Plans {
    epoch: Option<u64>,
    latest: Vec<PlanUpdateV1>,
}

impl Plans {
    pub(super) fn bind(&mut self, ack: &AttachAck) {
        if !ack.granted.observe || ack.session.state == HostedState::Closed {
            *self = Self::default();
            return;
        }
        let same_host = self.epoch == Some(ack.host_epoch);
        self.latest.retain(|row| {
            same_host
                && row.session_id == ack.session.session_id
                && row.cursor.generation == ack.head.generation
                && row.cursor <= ack.head
        });
        self.epoch = Some(ack.host_epoch);
    }

    pub(super) fn observe(&mut self, frame: &FrameEnvelope) {
        if self.epoch.is_none() {
            return;
        }
        let Some(next) = PlanUpdateV1::from_frame(frame) else {
            return;
        };
        if let Some(index) = self.latest.iter().position(|row| {
            row.session_id == next.session_id
                && row.agent == next.agent
                && row.plan_id == next.plan_id
        }) {
            let previous = &self.latest[index];
            if previous.cursor > next.cursor || previous.revision >= next.revision {
                return;
            }
            self.latest.remove(index);
        } else if self
            .latest
            .iter()
            .filter(|row| row.agent.is_some() == next.agent.is_some())
            .count()
            >= MAX_PER_ORIGIN
        {
            return;
        }
        self.latest.push(next);
    }

    pub(super) fn snapshot(
        &self,
        session: &SessionId,
        head: Option<Cursor>,
    ) -> Vec<MobileSessionPlanUpdate> {
        let Some(head) = head else {
            return Vec::new();
        };
        self.latest
            .iter()
            .rev()
            .filter(|row| {
                &row.session_id == session
                    && row.cursor.generation == head.generation
                    && row.cursor <= head
            })
            .map(|row| MobileSessionPlanUpdate {
                session_id: row.session_id.to_string(),
                agent: row.agent.as_ref().map(ToString::to_string),
                cursor: row.cursor.into(),
                plan_id: row.plan_id.clone(),
                revision: row.revision,
                summary: row.summary.clone(),
            })
            .collect()
    }
}
