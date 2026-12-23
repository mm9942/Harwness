//! Server-side producer for a single, explicitly exposed creator session.
//! The grant is independent of the listener's signed membership and route
//! proof. Both are checked on each observation and each response.

mod grant;
mod projection;
mod watch;
pub(crate) use grant::allow;

use std::{
    collections::HashMap,
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, TryLockError, Weak},
    time::{Duration, Instant},
};

use harw_node_listener::ServerDiagnostics;
use harw_protocol::{
    PortError, PortFuture,
    endpoint::{
        DiagnosticDomain, DiagnosticOperation as Op, DiagnosticResult, EndpointDescriptor,
        EndpointKind, EndpointRef, GrantTerms, MAX_ENDPOINTS, context,
    },
};
use harw_session_host::{SessionHost, membership::VerifiedUserMembership as Member};
use harw_types::{DeviceId, NodeId};

use crate::personal_uia_provision::open_private;
use grant::Grant;
use projection::{Current, Projection, seconds};
use watch::{Publisher, Scope, View};

struct Record {
    grant: Grant,
    route: u64,
    deadline: Instant,
    projection: Projection,
    sampling: bool,
    /// Latest stop request of the local operator that has been applied.
    stopped: u64,
    /// Actual state for the operator who holds the grant open.
    publisher: Publisher,
}

struct Core {
    host: Arc<SessionHost>,
    dir: File,
    remote: PathBuf,
    node: NodeId,
    pin: [u8; 32],
    records: Mutex<HashMap<DeviceId, Record>>,
}

struct Server(Arc<Core>);

pub(crate) fn mount(
    host: Arc<SessionHost>,
    remote: &Path,
    node: &NodeId,
    public_key: &[u8],
) -> Option<Arc<dyn ServerDiagnostics>> {
    Some(Arc::new(Server(Arc::new(Core {
        host,
        dir: open_private(remote).ok()?,
        remote: remote.to_owned(),
        node: node.clone(),
        pin: harw_node_transport::node_key_fingerprint(public_key)?,
        records: Mutex::default(),
    }))))
}

impl Record {
    /// Keep a tombstone until the monotonic deadline. A temporarily missing
    /// policy file must never let this same revision move to another launch.
    fn retire(&mut self, now: Instant) {
        self.route = 0;
        self.projection = Projection::new(now, self.grant.budget())
            .named(self.grant.runtime_epoch, self.grant.revision);
        self.sampling = false;
        self.publisher = Publisher::default();
    }

    /// The local operator can end running captures at any time without
    /// touching the grant. Requests for another grant are never applied.
    fn stop_captures(&mut self, dir: &File, now: Instant) {
        if let Some(request) = watch::stop_request(dir, &self.grant)
            && request > self.stopped
        {
            self.projection.stop_captures(now);
            self.stopped = request;
        }
    }

    fn publish(&mut self, dir: &File, now: Instant) {
        // Context-only grants have neither captures nor subscriptions.
        if self.grant.context || self.route == 0 {
            return;
        }
        let view = View {
            scope: Scope::of(&self.grant),
            stopped: self.stopped,
            captures: self.projection.running_captures(now),
            subscriptions: self.projection.running_subscriptions(now),
            purposes: self.projection.running_purposes(now),
        };
        self.publisher.publish(dir, &self.grant.viewer.device, view);
    }

    fn descriptor(&self, now: Instant) -> Option<EndpointDescriptor> {
        let duration = self
            .deadline
            .checked_duration_since(now)?
            .min(self.grant.remaining()?);
        let descriptor = EndpointDescriptor {
            target: EndpointRef {
                node: self.grant.server.clone(),
                runtime_epoch: self.grant.runtime_epoch,
                grant_revision: self.grant.revision,
                route_epoch: self.route,
            },
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            allow_capture: self.grant.capture,
            remaining_secs: seconds(duration),
        };
        descriptor.valid().then_some(descriptor)
    }
}

/// Every holder is short. The wait is bounded, because a delivery check
/// holds membership locks which a query may need.
fn wait<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    for _ in 0..25 {
        match mutex.try_lock() {
            Ok(value) => return Some(value),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(1)),
            Err(TryLockError::Poisoned(_)) => return None,
        }
    }
    None
}

impl Core {
    fn records(&self) -> Option<MutexGuard<'_, HashMap<DeviceId, Record>>> {
        wait(&self.records)
    }

    fn authorized(&self, viewer: &Member) -> Option<Grant> {
        let pinned = self.dir.metadata().ok()?;
        let current = open_private(&self.remote).ok()?.metadata().ok()?;
        if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
            return None;
        }
        let grant = Grant::read(&self.dir, viewer)?;
        if grant.server != self.node
            || grant.pin != self.pin
            || !self
                .host
                .admits_owner_epoch(grant.runtime_epoch.try_into().ok()?)
        {
            return None;
        }
        Some(grant)
    }

    fn descriptor(
        &self,
        viewer: &Member,
        route_epoch: u64,
        context: bool,
    ) -> Option<(EndpointDescriptor, Grant)> {
        if route_epoch == 0 {
            return None;
        }
        let grant = self.authorized(viewer)?;
        if grant.context != context {
            return None;
        }
        self.host
            .endpoint_session_sample(viewer, &grant.session, false)?;
        let now = Instant::now();
        let mut records = self.records()?;
        records.retain(|_, record| now < record.deadline);
        if let Some(record) = records.get_mut(&viewer.device)
            && record.grant.revision == grant.revision
        {
            // A signed cutover must not silently renew another publication's grant.
            if record.grant != grant || record.route != route_epoch {
                record.retire(now);
                return None;
            }
            let row = record.descriptor(now);
            // While leases run, sampling keeps the state current. Otherwise a
            // failed first publication is made up for here.
            if !record.sampling {
                record.publish(&self.dir, now);
            }
            return row.map(|row| (row, grant));
        }
        if records.len() >= MAX_ENDPOINTS && !records.contains_key(&viewer.device) {
            return None;
        }
        let record = Record {
            route: route_epoch,
            deadline: now + grant.remaining()?,
            projection: Projection::new(now, grant.budget())
                .named(grant.runtime_epoch, grant.revision),
            grant: grant.clone(),
            sampling: false,
            stopped: 0,
            publisher: Publisher::default(),
        };
        let row = record.descriptor(now)?;
        // Replacing an older record releases its state file first.
        records.insert(viewer.device.clone(), record);
        if let Some(record) = records.get_mut(&viewer.device) {
            record.publish(&self.dir, now);
        }
        Some((row, grant))
    }

    fn session_context(
        &self,
        viewer: &Member,
        route_epoch: u64,
        request: &context::Request,
        initial: bool,
    ) -> Option<context::Reply> {
        if !request.valid() {
            return None;
        }
        let target = self.descriptor(viewer, route_epoch, true)?.0.target;
        let grant = self.authorized(viewer)?;
        let mut records = self.records()?;
        let record = records.get_mut(&viewer.device)?;
        let now = Instant::now();
        if !grant.context
            || grant.session != request.session
            || grant.runtime_epoch != request.runtime_epoch
            || grant != record.grant
            || record.descriptor(now)?.target != target
            || initial && !record.projection.admit(now)
        {
            return None;
        }
        let observation = self.host.endpoint_session_context(viewer, &grant.session)?;
        let remaining = record
            .deadline
            .checked_duration_since(Instant::now())?
            .min(grant.remaining()?);
        let reply = context::Reply {
            viewer: grant.viewer,
            target,
            session: grant.session,
            remaining_ms: u32::try_from(remaining.as_millis()).ok()?,
            observation,
        };
        reply.valid_for(request).then_some(reply)
    }

    fn query(
        self: &Arc<Self>,
        viewer: &Member,
        target: &EndpointRef,
        operation: Op,
        current: Current,
    ) -> Result<DiagnosticResult, PortError> {
        if !current() {
            return Err(PortError::Revoked);
        }
        let grant = self.authorized(viewer).ok_or(PortError::NotFound)?;
        let terms = grant.terms.as_ref().ok_or(PortError::NotFound)?;
        let Some(mut records) = self.records() else {
            return Ok(DiagnosticResult::Busy);
        };
        let record = records.get_mut(&viewer.device).ok_or(PortError::NotFound)?;
        let now = Instant::now();
        let descriptor = record.descriptor(now).ok_or(PortError::NotFound)?;
        if grant.context
            || record.grant != grant
            || descriptor.target != *target
            || !descriptor.allows_under(terms, &operation)
            || !grant.covers(&operation)
        {
            return Err(PortError::NotFound);
        }
        if !record.projection.admit(now) {
            return Ok(DiagnosticResult::Busy);
        }
        record.stop_captures(&self.dir, now);
        record.projection.active(now);
        let mut sample = self
            .host
            .endpoint_session_sample(viewer, &grant.session, record.projection.tracing())
            .ok_or(PortError::NotFound)?;
        // Reads the job store, so only for an actual inspection. A bundle
        // contains one.
        if matches!(&operation, Op::InspectV2 { .. } | Op::BundlePreview { .. }) {
            let (workers, jobs) = self
                .host
                .endpoint_session_work(viewer, &grant.session)
                .ok_or(PortError::NotFound)?;
            sample.detail.workers = workers;
            sample.detail.jobs = jobs;
        }
        if !current() {
            return Err(PortError::Revoked);
        }
        if self.authorized(viewer).as_ref() != Some(&grant)
            || record.descriptor(Instant::now()).is_none()
        {
            record.retire(now);
            return Err(PortError::Revoked);
        }
        record.projection.observe(now, sample);
        let response = record.projection.query(now, operation, current);
        record.publish(&self.dir, now);
        if record.projection.active(now) && !record.sampling {
            record.sampling = true;
            let source = Arc::downgrade(self);
            let viewer = viewer.clone();
            tokio::spawn(sample_loop(source, viewer, grant));
        }
        Ok(response)
    }

    fn tick(&self, viewer: &Member, grant: &Grant) -> bool {
        let authorized = self.authorized(viewer);
        let Ok(mut records) = self.records.try_lock() else {
            return true;
        };
        let Some(record) = records.get_mut(&viewer.device) else {
            return false;
        };
        if record.grant != *grant {
            return false;
        }
        let now = Instant::now();
        if now >= record.deadline {
            records.remove(&viewer.device);
            return false;
        }
        if authorized.as_ref() != Some(grant) || record.route == 0 {
            record.retire(now);
            return false;
        }
        record.stop_captures(&self.dir, now);
        if !record.projection.active(now) {
            record.sampling = false;
            record.publish(&self.dir, now);
            return false;
        }
        if let Some(sample) =
            self.host
                .endpoint_session_sample(viewer, &grant.session, record.projection.tracing())
        {
            let sampled = Instant::now();
            if !record.projection.active(sampled) {
                record.sampling = false;
                record.publish(&self.dir, sampled);
                return false;
            }
            record.projection.observe(now, sample);
            record.publish(&self.dir, sampled);
        } else {
            record.retire(now);
            return false;
        }
        true
    }
}

async fn sample_loop(source: Weak<Core>, viewer: Member, grant: Grant) {
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (weak, member, binding) = (source.clone(), viewer.clone(), grant.clone());
        let running = tokio::task::spawn_blocking(move || {
            weak.upgrade()
                .is_some_and(|core| core.tick(&member, &binding))
        })
        .await;
        if !matches!(running, Ok(true)) {
            return;
        }
    }
}

impl ServerDiagnostics for Server {
    fn descriptor(
        &self,
        viewer: &Member,
        route_epoch: u64,
    ) -> Option<(EndpointDescriptor, GrantTerms)> {
        let (row, grant) = self.0.descriptor(viewer, route_epoch, false)?;
        Some((row, grant.terms?))
    }

    fn session_context(
        &self,
        viewer: &Member,
        route_epoch: u64,
        request: &context::Request,
    ) -> Option<context::Reply> {
        self.0.session_context(viewer, route_epoch, request, true)
    }

    fn session_context_current(
        &self,
        viewer: &Member,
        route_epoch: u64,
        request: &context::Request,
        expected: &context::Reply,
    ) -> bool {
        self.0
            .session_context(viewer, route_epoch, request, false)
            .is_some_and(|reply| {
                reply.target == expected.target
                    && reply.viewer == expected.viewer
                    && reply.session == expected.session
                    && reply.observation == expected.observation
                    && reply.remaining_ms <= expected.remaining_ms
            })
    }

    fn query<'a>(
        &'a self,
        viewer: &'a Member,
        target: &'a EndpointRef,
        operation: Op,
        current: Current,
    ) -> PortFuture<'a, DiagnosticResult> {
        let (server, viewer, target) = (self.0.clone(), viewer.clone(), target.clone());
        Box::pin(async move {
            tokio::task::spawn_blocking(move || server.query(&viewer, &target, operation, current))
                .await
                .map_err(|_| PortError::NotFound)?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_held_lock_is_waited_for_only_briefly() {
        let mutex = Mutex::new(7);
        let held = mutex.try_lock();
        assert!(held.is_ok() && wait(&mutex).is_none());
        drop(held);
        assert_eq!(wait(&mutex).as_deref(), Some(&7));
    }

    #[test]
    fn a_short_holder_does_not_hide_the_records() -> Result<(), mpsc::RecvError> {
        let mutex = Mutex::new(7);
        std::thread::scope(|scope| {
            let (taken, ready) = mpsc::channel();
            let (go, started) = mpsc::channel();
            let source = &mutex;
            scope.spawn(move || {
                let _held = source.lock();
                let _ = taken.send(());
                let _ = started.recv();
                std::thread::sleep(Duration::from_millis(2));
            });
            ready.recv()?;
            let _ = go.send(());
            assert_eq!(wait(&mutex).as_deref(), Some(&7));
            Ok(())
        })
    }

    #[test]
    fn records_of_a_failed_holder_are_not_used() {
        let mutex = Arc::new(Mutex::new(7));
        let broken = Arc::clone(&mutex);
        let holder = std::thread::spawn(move || {
            let _held = broken.lock();
            std::panic::resume_unwind(Box::new("holder"));
        });
        assert!(holder.join().is_err());
        assert!(wait(&mutex).is_none());
    }
}
