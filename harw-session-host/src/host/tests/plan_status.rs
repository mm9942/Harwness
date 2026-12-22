use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use harw_protocol::{
    PortError, SessionPort,
    plan_status::{
        GoalPhaseV1, GoalStatusV1, PLAN_STATUS_WIRE_MINOR, PlanStatusReply, PlanStatusRequest,
        negotiated,
    },
    session_wire::{CreateParams, HelloParams, features},
};
use harw_types::PermissionTier;
use jiff::Timestamp;

use super::{TestResult, attach, fixture, local};
use crate::{ClientIdentity, host::plan_status::PlanStatusSource, record::HostedSessionRecord};

struct Selected(AtomicBool);
impl PlanStatusSource for Selected {
    fn admitted(&self, _: &ClientIdentity, _: u64) -> bool {
        self.0.load(Ordering::Acquire)
    }
    fn with_status(
        &self,
        identity: &ClientIdentity,
        epoch: u64,
        _: &HostedSessionRecord,
        request: &PlanStatusRequest,
        attachment: &str,
        publish: &mut dyn FnMut(PlanStatusReply) -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        if !self.admitted(identity, epoch) {
            return Err(PortError::Revoked);
        }
        let now = Timestamp::now();
        publish(PlanStatusReply {
            session_id: request.session_id.clone(),
            head: request.head,
            checked_at: now,
            expires_at: Timestamp::from_second(now.as_second() + 30)
                .map_err(|_| PortError::Revoked)?,
            binding: blake3::hash(attachment.as_bytes()).to_hex().to_string(),
            goal: request.expected_binding.is_some().then(|| GoalStatusV1 {
                id: "d".repeat(16),
                revision: 1,
                status: GoalPhaseV1::Active,
            }),
            plan: None,
            kanban: None,
        })
    }
}

fn handshake() -> HelloParams {
    HelloParams {
        client_label: "status".into(),
        wire_minor: PLAN_STATUS_WIRE_MINOR,
        features: vec![features::PLAN_STATUS_V1.into()],
        requested_caps: None,
    }
}

#[tokio::test]
async fn requires_an_installed_source_and_remote_carrier() -> TestResult {
    let fx = fixture()?;
    let conn = fx.host.connect(local(1, PermissionTier::Operator))?;
    assert!(!negotiated(&conn.hello(handshake()).await?));
    fx.host
        .install_plan_status(Arc::new(Selected(AtomicBool::new(true))))?;
    let mut device = local(1, PermissionTier::Operator);
    device.device = Some(harw_types::DeviceId::try_from_str("device")?);
    let remote = fx.host.connect(device)?;
    assert!(!negotiated(&remote.hello(handshake()).await?));
    Ok(())
}

#[tokio::test]
async fn delivery_rechecks_grant_creator_attachment_and_head() -> TestResult {
    let fx = fixture()?;
    let grant = Arc::new(Selected(AtomicBool::new(true)));
    fx.host.install_plan_status(grant.clone())?;
    let client = fx.host.connect(local(1, PermissionTier::Operator))?;
    assert!(negotiated(&client.hello(handshake()).await?));
    let session = client.create(CreateParams::default()).await?.session_id;
    let (ack, _stream) = client.attach(attach(&session, None)).await?;
    let bind = PlanStatusRequest {
        session_id: session.clone(),
        head: ack.head,
        expected_binding: None,
    };
    let empty = client.plan_status(bind.clone()).await?;
    assert!(empty.goal.is_none());
    let inspect = empty.inspection(&bind)?;
    let reply = client.plan_status(inspect.clone()).await?;
    assert!(reply.goal.is_some());
    assert!(client.plan_status(inspect.clone()).await.is_err());
    let mut writes = 0;
    let mut publish = || {
        writes += 1;
        Ok(())
    };
    client.while_plan_status_current(&inspect, &reply, &mut publish)?;
    grant.0.store(false, Ordering::Release);
    assert!(
        client
            .while_plan_status_current(&inspect, &reply, &mut publish)
            .is_err()
    );
    grant.0.store(true, Ordering::Release);
    let fresh = client.plan_status(bind.clone()).await?;
    let inspect = fresh.inspection(&bind)?;
    let mut changed = inspect.clone();
    changed.head.durable = changed.head.durable.saturating_add(1);
    assert!(client.plan_status(changed).await.is_err());
    assert!(client.plan_status(inspect.clone()).await.is_err());
    let inspect = client.plan_status(bind.clone()).await?.inspection(&bind)?;
    client.detach(session.clone()).await?;
    assert!(
        client
            .while_plan_status_current(&inspect, &reply, &mut publish)
            .is_err()
    );
    let (_ack, _replacement) = client.attach(attach(&session, None)).await?;
    assert!(client.plan_status(inspect).await.is_err());
    assert_eq!(writes, 1);
    let other = fx.host.connect(local(2, PermissionTier::Operator))?;
    other.hello(handshake()).await?;
    let (ack, _other) = other.attach(attach(&session, None)).await?;
    assert!(
        other
            .plan_status(PlanStatusRequest {
                head: ack.head,
                ..bind
            })
            .await
            .is_err()
    );
    Ok(())
}
