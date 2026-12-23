//! Change only the physical Client route while the real detached Intent
//! Cycle is waiting for its first model response.

use harw_job_runtime::StoredJob;
use harw_node_transport::node_key_fingerprint;
use harw_onion::rotation::LocatorGeneration;
use harw_protocol::{
    PortError, SessionPort,
    channel::CLIENT_ONION_SERVICE,
    onion_rollover::{RolloverPlane, RouteScope},
    session_wire::CreateParams,
    uia::{AssistantJobState, AssistantJobStatusReply, AssistantJobStatusRequest},
};
use harw_session_host::membership::VerifiedUserMembership;
use harw_session_remote::{
    AssistantActivityConnection, ConnectCancellation, ConnectOptions, RemotePort, RoutePolicy,
    rollover::{MountedRollover, PinMount, RolloverEnrollment, RolloverPhase},
};
use harw_session_ws::codec::{CloseReason, peer_close_error};
use tokio::{
    runtime::Runtime,
    time::{Instant as Deadline, timeout, timeout_at},
};

use super::*;
use crate::{
    admin::membership::Registry, attach_cmd::hosted::FixtureCheckpoint,
    onion_rollover::SignedRoutes, session_serve_remote::RemoteIngress,
};

const PREPARE: Duration = Duration::from_secs(420);
const RPC: Duration = Duration::from_secs(30);

#[path = "signed_cutover/internal.rs"]
mod internal;

/// The synchronous fixture owns teardown also when a setup step or a
/// parked-worker assertion fails. No detached receipt task is needed.
struct Server<'a> {
    runtime: &'a Runtime,
    resources: Option<(SignedRoutes, RemoteIngress)>,
}

impl Server<'_> {
    fn routes(&mut self) -> TestResult<&mut SignedRoutes> {
        self.resources
            .as_mut()
            .map(|(routes, _)| routes)
            .ok_or_else(|| "cycle publishers were already stopped".into())
    }

    fn shutdown(&mut self) -> TestResult {
        let Some((routes, ingress)) = self.resources.take() else {
            return Ok(());
        };
        self.runtime.block_on(async {
            let (stopped, _) = timeout(RPC, async {
                tokio::join!(routes.shutdown(), ingress.shutdown())
            })
            .await?;
            stopped
        })
    }
}

impl Drop for Server<'_> {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

struct Observation {
    selector: AssistantJobStatusRequest,
    original: StoredJob,
    successor: AssistantJobStatusReply,
}

pub(super) struct Cutover<'a> {
    activity: AssistantActivityConnection,
    predecessor: RemotePort,
    client: Arc<MountedRollover>,
    cancel: ConnectCancellation,
    observed: Option<Observation>,
    parallel: Option<internal::Window>,
    server: Server<'a>,
}

impl<'a> Cutover<'a> {
    pub(super) fn start(
        runtime: &'a Runtime,
        root: &Path,
        remote: &Path,
        origin: &VerifiedUserMembership,
        host: onion_overlap::FixtureHost,
    ) -> TestResult<Self> {
        let root = root.join("signed-client");
        DirBuilder::new().mode(0o700).create(&root)?;
        let checkpoint = root.join("client-floor");
        DirBuilder::new().mode(0o700).create(&checkpoint)?;

        // This fixture enrolls more than one device. The policy revision
        // belongs to the entire roster, the issue revision to the origin.
        let roster: Value =
            serde_json::from_slice(&fs::read(remote.join("user-device-membership-v1.json"))?)?;
        let scope = RouteScope {
            deployment: "cycle-fixture".into(),
            service: CLIENT_ONION_SERVICE.into(),
            plane: RolloverPlane::Client,
            node: host.node.identity.node_id.to_string(),
            transport_fingerprint: node_key_fingerprint(&host.node.identity.public_key)
                .ok_or("missing fixture coordinator pin")?,
            tenant: origin.tenant.to_string(),
            recipient_node: origin.node.to_string(),
            recipient_fingerprint: origin.key_fingerprint,
            enrollment_revision: origin.issued_revision,
            policy_revision: roster["revision"]
                .as_u64()
                .ok_or("missing roster revision")?,
            authority_id: "cycle-locator".into(),
            authority_version: 1,
        };
        let (routes, genesis, authority) = SignedRoutes::provision(&root, remote, scope.clone())?;
        let intake = host.ingress.intake();
        let mut server = Server {
            runtime,
            resources: Some((routes, host.ingress)),
        };
        let registry = Registry::open(remote.to_path_buf())?;
        let member = origin.clone();
        let floor = FixtureCheckpoint::open(&checkpoint, &scope, true, move || {
            registry
                .owner_provisioning_membership(&member.device)
                .is_ok_and(|current| current == member)
        })?;
        let recipient = host.phone.identity.clone();
        let (profile, connector) = {
            let _entered = runtime.enter();
            onion_overlap::dialer(&root, &host.node, host.phone, &genesis)?
        };
        let enrollment = RolloverEnrollment::from_trusted_profile(
            scope,
            &profile,
            &recipient,
            authority,
            LocatorGeneration::FIRST,
        )?;
        let client = Arc::new(connector.mount_rollover(
            &root.join("client-journal"),
            enrollment,
            Arc::new(floor),
            PinMount::ProvisionIfAbsent,
        )?);
        let cancel = ConnectCancellation::new();
        let routes = server.routes()?;
        runtime.block_on(routes.publish(intake))?;
        // The optional independent Internal worker gets its own startup
        // budget before either Client stage freshness or cycle lease starts.
        let parallel = runtime.block_on(internal::Window::open())?;
        let (predecessor, activity) = runtime.block_on(async {
            let deadline = Deadline::now() + PREPARE;
            timeout_at(deadline, async {
                // A fixed, authenticated wire has no SDK generation fence.
                // Its post-Commit refusal must come from the listener.
                let predecessor = RemotePort::new(
                    connector
                        .connect(
                            &profile,
                            RoutePolicy::OnionOnly,
                            ConnectOptions::new("cycle predecessor fence"),
                            &cancel,
                        )
                        .await?,
                );
                assert_eq!(
                    predecessor.connection().authenticated_node(),
                    Some(&host.node.identity.node_id),
                );
                predecessor.create(CreateParams::default()).await?;
                let opening = Deadline::now();
                let activity = client
                    .connect_assistant_activity(deadline, &cancel)
                    .await
                    .map_err(|error| format!("initial activity on the predecessor: {error}"))?;
                routes
                    .stage(&client, &cancel, opening, deadline)
                    .await
                    .map_err(|error| format!("stage the signed Client candidate: {error}"))?;
                Ok::<_, Box<dyn std::error::Error>>((predecessor, activity))
            })
            .await?
        })?;
        Ok(Self {
            activity,
            predecessor,
            client,
            cancel,
            observed: None,
            parallel,
            server,
        })
    }

    pub(super) fn commit(
        &mut self,
        selector: AssistantJobStatusRequest,
        jobs: &JobStore,
        records: &HostRecords,
        original: &StoredJob,
        release_by: Deadline,
    ) -> TestResult {
        let sessions = records.list()?;
        assert_eq!(sessions.len(), 1);
        assert_eq!(selector.work_id, original.job.id);
        assert_eq!(
            self.activity.coordinator_epoch(),
            selector.instance.coordinator.epoch.get()
        );
        assert_eq!(original.lease_epoch, 1);
        assert_eq!(original.job.attempts, 0);
        assert!(original.completion.is_none() && original.cancellation.is_none());
        let first = original.lease.as_ref().ok_or("missing first cycle lease")?;
        assert_eq!(first.holder, "personal-uia-cycle");
        assert!(!first.nonce.is_empty());

        // The loopback server can start its timer before the submit process
        // exits. Leave time to release the request even on a timeout,
        // without counting on a later heartbeat to extend the claim.
        let now = Deadline::now();
        let lease_left = Duration::try_from(first.expires_at.duration_since(Timestamp::now()))?;
        let deadline = release_by.min(now + lease_left) - Duration::from_secs(10);
        if deadline <= now {
            return Err("no time left for a live cycle cutover".into());
        }
        let runtime = self.server.runtime;
        let previous = runtime.block_on(async {
            timeout_at(deadline, async {
                let pin = self.client.status().await?;
                assert_eq!(pin.active_generation, LocatorGeneration::FIRST);
                assert_eq!(pin.phase, RolloverPhase::Staged);
                let previous = self
                    .activity
                    .job_status(selector.clone(), &self.cancel)
                    .await?;
                assert_eq!(previous.state, AssistantJobState::Running);
                assert!(previous.result.is_none());
                assert!(previous.job_revision >= original.revision);
                let before = self.predecessor.list().await?;
                assert_eq!(before.len(), 1);
                assert_eq!(before[0].session_id, sessions[0].session_id);
                Ok::<_, Box<dyn std::error::Error>>(previous)
            })
            .await?
        })?;

        // Independently read the durable claim after the predecessor RPCs
        // and immediately before the signed decision.
        let before = jobs.get(&selector.work_id)?;
        assert!(before.revision >= previous.job_revision);
        check_lease(original, &before)?;
        if let Some(window) = &mut self.parallel {
            window.before(&before)?;
        }
        if Deadline::now() >= deadline {
            return Err("cycle cutover timed out before commit".into());
        }
        let routes = self.server.routes()?;
        let successor = runtime.block_on(async {
            timeout_at(deadline, async {
                let activity = routes
                    .commit_and_open_activity(&self.client, &self.cancel, deadline)
                    .await
                    .map_err(|error| {
                        format!("confirm signed Client and open successor: {error}")
                    })?;

                let refused = self.predecessor.create(CreateParams::default()).await;
                // A failed dial or unrelated disconnect is not a drain verdict.
                let drained = peer_close_error(Some(CloseReason::Draining.to_close_frame()));
                assert_eq!(refused.err(), Some(drained));
                routes.check_cutover()?;
                // The managed visit must fail its local generation check,
                // independently of the listener's drain verdict above.
                let retired = self
                    .activity
                    .job_status(selector.clone(), &self.cancel)
                    .await;
                assert_eq!(
                    retired.err(),
                    Some(PortError::Transport("channel route retired".into()))
                );
                assert_eq!(
                    activity.coordinator_epoch(),
                    self.activity.coordinator_epoch()
                );
                // Discard the retired visit before resuming observation. Only
                // the admitted selector and its last observation cross the gap.
                drop(std::mem::replace(&mut self.activity, activity));
                let successor = self
                    .activity
                    .job_status(selector.clone(), &self.cancel)
                    .await?;
                assert!(successor.follows(&previous));
                assert!(successor.job_revision >= before.revision);
                assert_eq!(successor.state, AssistantJobState::Running);
                assert!(successor.result.is_none());
                Ok::<_, Box<dyn std::error::Error>>(successor)
            })
            .await?
        })?;
        assert_eq!(records.list()?, sessions);
        let held = jobs.get(&selector.work_id)?;
        assert!(held.revision >= successor.job_revision);
        check_lease(&before, &held)?;
        routes.check_cutover()?;
        routes.check_confirmation()?;
        if let Some(window) = &mut self.parallel {
            window.after(&held)?;
        }
        if Deadline::now() >= deadline {
            return Err("cycle cutover exceeded its live claim budget".into());
        }
        self.observed = Some(Observation {
            selector,
            original: original.clone(),
            successor,
        });
        Ok(())
    }

    pub(super) fn complete(mut self, completed: &StoredJob, recovered: &Value) -> TestResult {
        let observed = self
            .observed
            .take()
            .ok_or("missing successor observation")?;
        check_occurrence(&observed.original, completed);
        assert!(completed.lease.is_none());
        assert_eq!(
            recovered["activity"],
            serde_json::to_value(&observed.selector)?
        );
        self.server.runtime.block_on(async {
            timeout(RPC, async {
                let terminal = self
                    .activity
                    .job_status(observed.selector.clone(), &self.cancel)
                    .await?;
                assert!(terminal.follows(&observed.successor));
                assert_eq!(terminal.state, AssistantJobState::Completed);
                assert_eq!(terminal.job_revision, completed.revision);
                assert_eq!(terminal.updated_at, completed.job.updated_at);
                let result = terminal.result.ok_or("missing verified cycle result")?;
                assert_eq!(result.attempt_epoch.get(), 1);
                assert_eq!(result.verified_criteria.get(), 1);
                assert!(result.requires_owner_acceptance);
                assert_eq!(serde_json::to_value(result)?, recovered["result"]);
                let replay = self
                    .activity
                    .job_status(observed.selector, &self.cancel)
                    .await?;
                assert!(replay == terminal);
                let pin = self.client.status().await?;
                assert_eq!(pin.active_generation.get(), 2);
                assert_eq!(pin.phase, RolloverPhase::Committed);
                assert!(pin.commit_confirmed);
                Ok::<_, Box<dyn std::error::Error>>(())
            })
            .await?
        })?;
        self.server.routes()?.check_confirmation()?;
        if let Some(window) = self.parallel {
            self.server.runtime.block_on(window.complete())?;
        }
        drop((self.activity, self.predecessor, self.client));
        self.server.shutdown()
    }
}

fn check_occurrence(original: &StoredJob, current: &StoredJob) {
    assert_eq!(current.job.id, original.job.id);
    assert_eq!(current.scope, original.scope);
    assert_eq!(current.input, original.input);
    assert_eq!(current.submitted_at, original.submitted_at);
    assert!(current.revision >= original.revision);
    assert_eq!(current.lease_epoch, 1);
    assert_eq!(current.job.attempts, 0);
    assert!(current.cancellation.is_none());
}

fn check_lease(original: &StoredJob, current: &StoredJob) -> TestResult {
    check_occurrence(original, current);
    assert_eq!(current.job.state, JobState::Running);
    assert!(current.completion.is_none());
    let first = original.lease.as_ref().ok_or("missing first cycle lease")?;
    let held = current.lease.as_ref().ok_or("missing live cycle lease")?;
    assert_eq!(held.work_id, original.job.id);
    assert_eq!(held.epoch, original.lease_epoch);
    assert!(held.matches_token(&first.token()));
    assert_eq!(held.holder, first.holder);
    assert_eq!(held.acquired_at, first.acquired_at);
    assert_eq!(held.ttl, first.ttl);
    assert!(held.heartbeat_at >= first.heartbeat_at);
    assert!(held.expires_at >= first.expires_at);
    assert!(!held.is_expired(Timestamp::now()));
    Ok(())
}
