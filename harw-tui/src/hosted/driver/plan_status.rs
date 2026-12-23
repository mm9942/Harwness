//! Scope discovery and a read against that exact grant on one local port.

use std::sync::Weak;
use std::time::Instant;

use harw_protocol::plan_status::{PlanStatusReply, PlanStatusRequest, negotiated};

use super::*;

/// Dropping the selected connection invalidates this snapshot. Neither
/// the dialog nor a late reply can keep the port or its owner alive.
pub(crate) struct PlanSnapshot {
    port: Weak<dyn SessionPort>,
    source: Weak<dyn HostedConnector>,
    request: PlanStatusRequest,
    reply: PlanStatusReply,
    deadline: Instant,
    expires: jiff::Timestamp,
}

impl PlanSnapshot {
    pub(crate) fn matches(&self, session: &SessionId, head: Cursor) -> bool {
        &self.request.session_id == session && self.request.head == head
    }

    pub(crate) fn fresh(&self) -> bool {
        Instant::now() < self.deadline && jiff::Timestamp::now() < self.expires
    }

    pub(crate) fn project<T>(
        &self,
        render: impl FnOnce(&PlanStatusReply, jiff::Timestamp) -> T,
    ) -> Option<T> {
        if !self.fresh() {
            return None;
        }
        let port = self.port.upgrade()?;
        let source = self.source.upgrade()?;
        let value = guarded(&*port, &*source, &self.request, &self.reply, |reply| {
            render(reply, self.expires)
        })
        .ok()?;
        self.fresh().then_some(value)
    }
}

// Only construct in-memory display data in the host's guarded callback.
// Terminal writes and source verification stay outside the store locks.
fn guarded<T>(
    port: &dyn SessionPort,
    source: &dyn HostedConnector,
    request: &PlanStatusRequest,
    reply: &PlanStatusReply,
    render: impl FnOnce(&PlanStatusReply) -> T,
) -> Result<T, PortError> {
    if !source.supports_plan_status() {
        return Err(PortError::Revoked);
    }
    source.verify()?;
    reply.validate_at(request, jiff::Timestamp::now())?;
    let mut render = Some(render);
    let mut result = None;
    port.while_plan_status_current(request, reply, &mut || {
        let project = render.take().ok_or(PortError::Revoked)?;
        result = Some(project(reply));
        Ok(())
    })?;
    source.verify()?;
    reply.validate_at(request, jiff::Timestamp::now())?;
    result.ok_or(PortError::Revoked)
}

fn deadline(start: Instant, reply: &PlanStatusReply) -> Result<Instant, PortError> {
    let nanos = reply.expires_at.as_nanosecond() - reply.checked_at.as_nanosecond();
    let ttl = u64::try_from(nanos).map_err(|_| PortError::Revoked)?;
    start
        .checked_add(Duration::from_nanos(ttl))
        .ok_or(PortError::Revoked)
}

impl RemoteSessionOps {
    fn status_selection(
        &self,
        target: &AttachmentRef,
        head: Cursor,
        ticket: &Weak<()>,
    ) -> Result<(), PortError> {
        let selected = self.current(target)?;
        if ticket.strong_count() == 0
            || self.revoked
            || !target.belongs_to(&self.scope)
            || !self.source.supports_plan_status()
            || !self.connection.as_ref().is_some_and(|connection| {
                connection.plan_status_offered && negotiated(&connection.hello)
            })
            || !selected.caps.observe
            || selected.state.is_terminal()
            || selected.status_head != head
            || !selected.replay.expect_head().is_some_and(|ready| {
                ready.generation == head.generation && ready.durable == head.durable
            })
        {
            return Err(PortError::Revoked);
        }
        self.source.verify()
    }

    pub(super) async fn read_plan_status(
        &mut self,
        target: &AttachmentRef,
        head: Cursor,
        ticket: &Weak<()>,
    ) -> Result<Box<PlanSnapshot>, PortError> {
        self.status_selection(target, head, ticket)?;
        self.source.verify_caller().await?;
        let port = self.port()?;
        let bind = PlanStatusRequest {
            session_id: target.session.id.clone(),
            head,
            expected_binding: None,
        };
        bind.validate()?;
        self.status_selection(target, head, ticket)?;
        let started = Instant::now();
        let scope = call(port.plan_status(bind.clone())).await?;
        self.status_selection(target, head, ticket)?;
        let request = guarded(&*port, &*self.source, &bind, &scope, |reply| {
            reply.inspection(&bind)
        })??;
        let bound_until = deadline(started, &scope)?;
        self.status_selection(target, head, ticket)?;
        if Instant::now() >= bound_until {
            return Err(PortError::Revoked);
        }
        let read_started = Instant::now();
        let reply = call(port.plan_status(request.clone())).await?;
        self.status_selection(target, head, ticket)?;
        scope.validate_at(&bind, jiff::Timestamp::now())?;
        guarded(&*port, &*self.source, &request, &reply, |_| ())?;
        let snapshot = Box::new(PlanSnapshot {
            source: Arc::downgrade(&self.source),
            port: Arc::downgrade(&port),
            request,
            deadline: bound_until.min(deadline(read_started, &reply)?),
            expires: scope.expires_at.min(reply.expires_at),
            reply,
        });
        if !snapshot.fresh() {
            return Err(PortError::Revoked);
        }
        Ok(snapshot)
    }
}
