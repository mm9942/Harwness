//! Offline WS/SDK integration after a controlled job completion. The
//! identity mapping and worker state are supplied by the fixture. The device
//! grant journal, WS negotiation, private writes and SDK calls are real.

use std::{
    num::{NonZeroU32, NonZeroU64},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use harw_protocol::{
    ClientCaps, PortFuture,
    uia::{
        AssistantCapability, AssistantCycleResult, AssistantInstanceId, AssistantInstanceKey,
        AssistantInstanceRef, AssistantJobState, AssistantPresentationSnapshot, AssistantScope,
        CoordinatorRef,
    },
};
use harw_session_host::{
    AssistantGrantAuthority, ClientIdentity, ConnectionId, HostConfig, HostError, SessionHost,
    approvals::MemoryApprovals,
    driver::{CancelSignal, DriverFuture, EventSink, Setting, TurnDriver, TurnInput, TurnOutcome},
    membership::VerifiedUserMembership,
    replay::MemoryTranscripts,
    uia_grants::{AssistantMembershipGate, PersonalUiaGrantStore},
};
use harw_session_ws::{
    ConnectionEnd, Ports, Role, WebSocketStream, WsLimits,
    codec::CloseReason,
    dispatch::{AssistantPresentationPort, CarrierDecisionGate},
    response_guard::{PrivateResponse, PrivateResponseGuard},
    serve_connection_until,
};
use harw_types::{
    ApprovalActor, AuthStrength, DeviceId, IngressSurface, NodeId, PermissionTier, Principal,
    PrincipalKind, SessionId, TenantId, TrustZone, WorkId,
};
use tokio::{sync::Notify, task::JoinHandle};

use super::*;
use crate::{assistant_presentation::negotiated, assistant_submit_receipt::AssistantReceiptSource};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct NoTurns;

impl TurnDriver for NoTurns {
    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        no_turn()
    }

    fn run_turn(
        &self,
        _: TurnInput,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        no_turn()
    }

    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        no_turn()
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        no_turn()
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

fn no_turn<T: 'static>() -> DriverFuture<'static, T> {
    Box::pin(async {
        Err(HostError::Denied(
            "activity fixture has no turn driver".into(),
        ))
    })
}

/// Socket identity is fixed before dispatch and missing credentials cannot
/// select another member by editing a job status document.
struct Enrolled(Vec<VerifiedUserMembership>);

impl AssistantMembershipGate for Enrolled {
    fn with_current_member(
        &self,
        member: &VerifiedUserMembership,
        operation: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if self.0.contains(member) {
            operation()
        } else {
            Err(HostError::Revoked)
        }
    }
}

#[derive(Default)]
struct DeliveryBarrier {
    sampled: Notify,
    release: Notify,
}

struct ActivityReader {
    member: VerifiedUserMembership,
    grants: Arc<PersonalUiaGrantStore>,
    job: Arc<Mutex<AssistantJobStatusReply>>,
    gate: Arc<OnceLock<CarrierDecisionGate>>,
    next_reply: Arc<Mutex<Option<Arc<DeliveryBarrier>>>>,
}

impl AssistantPresentationPort for ActivityReader {
    fn presentation(
        &self,
        _: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn job_status_available(&self) -> bool {
        self.gate.get().is_some()
    }

    fn job_status(
        &self,
        request: AssistantJobStatusRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantJobStatusReply>> {
        Box::pin(async move {
            let grant = self
                .grants
                .current_grant(&request.instance, &self.member)?
                .filter(|grant| {
                    grant
                        .capabilities
                        .contains(&AssistantCapability::ObserveActivity)
                })
                .ok_or(PortError::NotFound)?;
            let value = self.job.lock().map_err(|_| PortError::Revoked)?.clone();
            value
                .validate_for(&request)
                .map_err(|_| PortError::NotFound)?;
            let barrier = self
                .next_reply
                .lock()
                .map_err(|_| PortError::Revoked)?
                .take();
            if let Some(barrier) = barrier {
                barrier.sampled.notify_one();
                barrier.release.notified().await;
            }
            let grants = Arc::clone(&self.grants);
            let carrier = self.gate.get().cloned().ok_or(PortError::Revoked)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new(move |transmit| {
                    carrier(&mut || {
                        grants
                            .with_current_delivery(
                                &grant.instance,
                                &grant.member,
                                grant.revision,
                                grant.expires_at,
                                AssistantCapability::ObserveActivity,
                                &mut || transmit().map_err(|_| HostError::Revoked),
                            )
                            .map_err(PortError::from)
                    })
                }),
            })
        })
    }
}

fn member(tenant: &TenantId, device: &str, fingerprint: u8) -> TestResult<VerifiedUserMembership> {
    Ok(VerifiedUserMembership {
        tenant: tenant.clone(),
        user_id: "fixture-owner".into(),
        device: DeviceId::try_from_str(device)?,
        node: NodeId::try_from_str(format!("node-{device}"))?,
        key_fingerprint: [fingerprint; 32],
        issued_revision: u64::from(fingerprint),
    })
}

fn identity(member: &VerifiedUserMembership) -> ClientIdentity {
    let actor = format!("device:{}", member.device);
    ClientIdentity {
        principal: Principal::trusted_ingress(
            PrincipalKind::Human,
            actor.clone(),
            IngressSurface::Gateway,
            PermissionTier::Observer,
        ),
        tenant: Some(member.tenant.clone()),
        caps: ClientCaps::OBSERVE,
        device: Some(member.device.clone()),
        authenticated_node: Some(member.node.clone()),
        authenticated_key_fingerprint: Some(member.key_fingerprint),
        actor: ApprovalActor::Operator { id: actor },
        label: "fixture observer".into(),
        zone: TrustZone::Remote,
        strength: AuthStrength::MutualTls,
        connection: ConnectionId::next(),
        agent: None,
    }
}

async fn connect(
    host: &SessionHost,
    expected: &AssistantInstanceRef,
    member: &VerifiedUserMembership,
    grants: Arc<PersonalUiaGrantStore>,
    job: Arc<Mutex<AssistantJobStatusReply>>,
    next_reply: Arc<Mutex<Option<Arc<DeliveryBarrier>>>>,
) -> TestResult<(AssistantActivityConnection, JoinHandle<ConnectionEnd>)> {
    let gate = Arc::new(OnceLock::new());
    let reader = ActivityReader {
        member: member.clone(),
        grants,
        job,
        gate: Arc::clone(&gate),
        next_reply,
    };
    let ports = Ports::assistant_with_carrier_gate(
        Arc::new(host.connect(identity(member))?),
        Arc::new(reader),
        move |bound| {
            let _ = gate.set(bound);
        },
    );
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let task = tokio::spawn(serve_connection_until(
        server,
        ports,
        WsLimits::default(),
        std::future::pending(),
    ));
    let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let options = connect_options();
    let node = expected.coordinator.node.clone();
    let connection = crate::conn::start(ws, &options, Some(node.clone()), false).await?;
    if !negotiated(connection.hello_ack(), &options) {
        return Err("ordinary pinned Assistant connector rejected the activity hello".into());
    }
    let lane = AssistantPresentationConnection::new(
        connection,
        node,
        expected.coordinator.key_fingerprint,
        AssistantReceiptSource::fixture(),
    );
    Ok((AssistantActivityConnection::new(lane), task))
}

#[tokio::test]
async fn completed_activity_is_independently_visible_and_revocation_fences_the_ws_reply()
-> TestResult {
    tokio::time::timeout(Duration::from_secs(10), exercise_activity()).await?
}

async fn exercise_activity() -> TestResult {
    let host_directory = tempfile::tempdir()?;
    let grant_directory = tempfile::tempdir()?;
    let host = SessionHost::open(
        HostConfig::new(host_directory.path().to_owned()),
        Arc::new(NoTurns),
        Arc::new(MemoryTranscripts::new()),
        Arc::new(MemoryApprovals::new()),
    )?;
    let tenant = TenantId::try_from_str("fixture-tenant")?;
    let node = NodeId::try_from_str("fixture-coordinator")?;
    let instance = AssistantInstanceRef {
        key: AssistantInstanceKey {
            scope: AssistantScope {
                issuer: node.clone(),
                issuer_key_fingerprint: [17; 32],
                tenant: tenant.clone(),
                user_id: "fixture-owner".into(),
            },
            instance_id: AssistantInstanceId::parse("fixture-assistant")?,
        },
        coordinator: CoordinatorRef {
            node,
            key_fingerprint: [17; 32],
            epoch: NonZeroU64::new(host.epoch()).ok_or("host epoch unavailable")?,
        },
    };
    let first = member(&tenant, "fixture-first", 1)?;
    let second = member(&tenant, "fixture-second", 2)?;
    let wrong = member(&tenant, "fixture-ungranted", 3)?;
    let enrolled = Arc::new(Enrolled(vec![first.clone(), second.clone(), wrong.clone()]));
    let directory = std::fs::File::open(grant_directory.path())?;
    let grants = Arc::new(PersonalUiaGrantStore::from_directory(
        directory,
        instance.clone(),
        enrolled,
    )?);
    let expires = serde_json::from_str("\"2099-01-01T00:00:00Z\"")?;
    let caps = [
        AssistantCapability::Discover,
        AssistantCapability::ObserveActivity,
    ];
    let first_revision = grants.grant(&first, None, expires, &caps)?;
    grants.grant(&second, None, expires, &caps)?;
    // The third device has an exact presentation grant but no activity grant.
    grants.grant(&wrong, None, expires, &[AssistantCapability::Discover])?;

    let request = AssistantJobStatusRequest {
        instance: instance.clone(),
        config_revision: NonZeroU64::MIN,
        trigger_id: WorkId::try_from_str("fixture-trigger")?,
        work_id: WorkId::try_from_str("fixture-occurrence")?,
    };
    let job = Arc::new(Mutex::new(AssistantJobStatusReply {
        instance: instance.clone(),
        config_revision: request.config_revision,
        trigger_id: request.trigger_id.clone(),
        work_id: request.work_id.clone(),
        job_revision: 3,
        state: AssistantJobState::Running,
        updated_at: serde_json::from_str("\"2026-04-04T00:00:00Z\"")?,
        result: None,
    }));
    let next_reply = Arc::new(Mutex::new(None));
    let (owner_phone, owner_ws) = connect(
        &host,
        &instance,
        &first,
        Arc::clone(&grants),
        Arc::clone(&job),
        Arc::clone(&next_reply),
    )
    .await?;
    let cancel = ConnectCancellation::new();
    let running = owner_phone.job_status(request.clone(), &cancel).await?;
    assert_eq!(running.state, AssistantJobState::Running);
    assert!(running.result.is_none());

    let witness = AssistantCycleResult {
        attempt_epoch: NonZeroU64::MIN,
        sequence: NonZeroU64::MIN,
        verified_criteria: NonZeroU32::MIN,
        requires_owner_acceptance: true,
    };
    {
        let mut job = job.lock().map_err(|_| "fixture job lock")?;
        job.job_revision += 1;
        job.state = AssistantJobState::Completed;
        job.updated_at = serde_json::from_str("\"2026-04-04T00:01:00Z\"")?;
        job.result = Some(witness);
    }

    let (second_phone, second_ws) = connect(
        &host,
        &instance,
        &second,
        Arc::clone(&grants),
        Arc::clone(&job),
        Arc::default(),
    )
    .await?;
    for device in [&owner_phone, &second_phone] {
        let completed = device.job_status(request.clone(), &cancel).await?;
        assert_eq!(completed.state, AssistantJobState::Completed);
        assert!(completed.job_revision > running.job_revision);
        assert_eq!(completed.result, Some(witness));
    }
    let (other_phone, other_ws) = connect(
        &host,
        &instance,
        &wrong,
        Arc::clone(&grants),
        Arc::clone(&job),
        Arc::default(),
    )
    .await?;
    assert!(matches!(
        other_phone.job_status(request.clone(), &cancel).await,
        Err(PortError::NotFound)
    ));
    let mut wrong_job = request.clone();
    wrong_job.work_id = WorkId::try_from_str("different-occurrence")?;
    assert!(matches!(
        second_phone.job_status(wrong_job, &cancel).await,
        Err(PortError::NotFound)
    ));

    let barrier = Arc::new(DeliveryBarrier::default());
    *next_reply.lock().map_err(|_| "fixture barrier lock")? = Some(Arc::clone(&barrier));
    let revoke = async {
        barrier.sampled.notified().await;
        let result = grants.revoke(&first.device, first_revision);
        barrier.release.notify_one();
        result
    };
    let (withdrawn, revision) =
        tokio::join!(owner_phone.job_status(request.clone(), &cancel), revoke);
    assert!(revision? > first_revision);
    assert!(
        withdrawn.is_err(),
        "a prepared private result crossed the revoked socket"
    );
    assert_eq!(owner_ws.await?, ConnectionEnd::Closed(CloseReason::Revoked));

    let (reopened, reopened_ws) =
        connect(&host, &instance, &first, grants, job, Arc::default()).await?;
    assert!(matches!(
        reopened.job_status(request.clone(), &cancel).await,
        Err(PortError::NotFound)
    ));
    assert_eq!(
        second_phone.job_status(request, &cancel).await?.result,
        Some(witness)
    );

    for task in [second_ws, other_ws, reopened_ws] {
        task.abort();
    }
    Ok(())
}
