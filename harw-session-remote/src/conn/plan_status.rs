//! Keep the content-free bind on the exact live subscription that received it.
//! Detach, replacement, lag, revocation or a changed cursor invalidate it.

use std::sync::Arc;

use harw_protocol::{
    Cursor, PortError,
    methods::METHOD_PLAN_STATUS,
    plan_status::{PlanStatusReply, PlanStatusRequest, negotiated},
    session_wire::{AttachAck, HelloAck, HelloParams, features::PLAN_STATUS_V1},
};
use harw_types::SessionId;

use super::{Effect, RemoteConnection, SubState, Subscription, lock};

pub(super) fn verify_negotiation(
    connection: &RemoteConnection,
    params: &HelloParams,
) -> Result<(), PortError> {
    let ack = connection.hello_ack();
    if ack.features.iter().any(|name| name == PLAN_STATUS_V1)
        && (connection.isolated_domain.is_some()
            || !negotiated(ack)
            || params.requested_caps.is_some_and(|caps| !caps.observe)
            || params
                .features
                .iter()
                .filter(|name| name.as_str() == PLAN_STATUS_V1)
                .count()
                != 1)
    {
        return Err(PortError::Protocol(
            "unsolicited plan status feature".into(),
        ));
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Observation {
    admitted: bool,
    retired: bool,
    serial: u64,
    bind: Option<Box<PlanStatusReply>>,
}

impl Observation {
    pub(super) fn retire(&mut self) {
        self.retired = true;
        self.bind = None;
    }
}

impl Subscription {
    pub(crate) fn admit_plan_status(
        &self,
        session: &SessionId,
        attach: &AttachAck,
        hello: &HelloAck,
    ) {
        lock(&self.state).plan.admitted = negotiated(hello)
            && attach.granted.observe
            && attach.host_epoch == hello.host_epoch
            && &attach.session.session_id == session;
    }
}

impl SubState {
    pub(super) fn ready_plan_head(&self) -> Option<Cursor> {
        if self.plan.admitted
            && !self.plan.retired
            && self.initial_ready
            && self.end.is_none()
            && !self.consumer_gone
        {
            self.last_checkpoint
        } else {
            None
        }
    }

    fn begin_plan_read(
        &mut self,
        query: &PlanStatusRequest,
    ) -> Result<(u64, Option<Box<PlanStatusReply>>), PortError> {
        if self.ready_plan_head() != Some(query.head) {
            return Err(PortError::Revoked);
        }
        let mut bind = self.plan.bind.take();
        if query.expected_binding.is_some() {
            let first = PlanStatusRequest {
                expected_binding: None,
                ..query.clone()
            };
            if bind
                .as_ref()
                .ok_or(PortError::Revoked)?
                .inspection(&first)?
                != *query
            {
                return Err(PortError::Revoked);
            }
        } else {
            bind = None;
        }
        self.plan.serial = self.plan.serial.checked_add(1).ok_or(PortError::Revoked)?;
        Ok((self.plan.serial, bind))
    }
}

impl RemoteConnection {
    fn plan_attachment(&self, session: &SessionId) -> Result<Arc<Subscription>, PortError> {
        self.require_live()?;
        lock(&self.shared.state)
            .subs
            .get(session)
            .cloned()
            .ok_or(PortError::Revoked)
    }

    pub(crate) async fn plan_status(
        &self,
        query: PlanStatusRequest,
    ) -> Result<PlanStatusReply, PortError> {
        query.validate()?;
        if self.isolated_domain.is_some() || !negotiated(self.hello_ack()) {
            return Err(PortError::Denied("plan status unavailable".into()));
        }
        let attachment = self.plan_attachment(&query.session_id)?;
        let (serial, bind) = lock(&attachment.state).begin_plan_read(&query)?;
        let reply: PlanStatusReply = self
            .call(METHOD_PLAN_STATUS, &query, Effect::None)
            .await
            .map_err(|error| {
                PortError::from_code(error.code(), "plan status unavailable".into())
            })?;
        reply.validate_for(&query)?;
        if let Some(first) = bind {
            first.validate_for(&PlanStatusRequest {
                expected_binding: None,
                ..query.clone()
            })?;
            if reply.checked_at < first.checked_at {
                return Err(PortError::Revoked);
            }
        }
        if !Arc::ptr_eq(&attachment, &self.plan_attachment(&query.session_id)?) {
            return Err(PortError::Revoked);
        }
        let mut state = lock(&attachment.state);
        if state.ready_plan_head() != Some(query.head) || state.plan.serial != serial {
            return Err(PortError::Revoked);
        }
        if query.expected_binding.is_none() {
            state.plan.bind = Some(Box::new(reply.clone()));
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_require_readiness_exact_position_and_a_prior_bind() {
        let mut query = PlanStatusRequest {
            session_id: SessionId::from_str("fixture"),
            head: Cursor::start(4),
            expected_binding: None,
        };
        let mut state = SubState {
            last_checkpoint: Some(query.head),
            ..Default::default()
        };
        assert!(state.begin_plan_read(&query).is_err());
        state.plan.admitted = true;
        assert!(state.begin_plan_read(&query).is_err());
        state.initial_ready = true;
        assert!(state.begin_plan_read(&query).is_ok());
        query.expected_binding = Some("a".repeat(64));
        assert!(state.begin_plan_read(&query).is_err());
        query.expected_binding = None;
        query.head.live = 1;
        assert!(state.begin_plan_read(&query).is_err());
        state.consumer_gone = true;
        assert!(state.ready_plan_head().is_none());
        state.consumer_gone = false;
        state.plan.retire();
        assert!(state.ready_plan_head().is_none());
    }
}
