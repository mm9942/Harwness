use super::*;
use harw_protocol::{
    methods::METHOD_PLAN_STATUS,
    plan_status::{PLAN_STATUS_WIRE_MINOR, PlanStatusReply, PlanStatusRequest, PlanStatusV1},
    session_wire::features::PLAN_STATUS_V1,
};
use serde_json::{Value, json};

pub(super) fn fixture(query: PlanStatusRequest) -> Result<PlanStatusReply, PortError> {
    let checked_at = jiff::Timestamp::now();
    Ok(PlanStatusReply {
        session_id: query.session_id,
        head: query.head,
        binding: "a".repeat(64),
        checked_at,
        expires_at: jiff::Timestamp::from_second(checked_at.as_second() + 30)
            .map_err(|_| PortError::Revoked)?,
        goal: None,
        plan: query.expected_binding.is_some().then(|| PlanStatusV1 {
            id: "c".repeat(16),
            revision: 3,
            total: 5,
            completed: 1,
            blocked: 2,
        }),
        kanban: None,
    })
}

async fn call(rig: &mut Harness, method: &str, params: Value) -> TestResult<ResponseEnvelope> {
    rig.client.send(request("read", method, params)?).await?;
    response(&mut rig.client).await
}

async fn open(enabled: bool) -> TestResult<Harness> {
    let mut rig = harness(WsLimits::default(), 2, 2).await;
    let features: Vec<_> = enabled.then_some(PLAN_STATUS_V1).into_iter().collect();
    let hello = call(
        &mut rig,
        METHOD_SESSION_HELLO,
        json!({
            "client_label":"fixture", "wire_minor": PLAN_STATUS_WIRE_MINOR, "features": features,
        }),
    )
    .await?;
    assert!(hello.error.is_none());
    Ok(rig)
}

fn bind(id: &str) -> Value {
    json!({"session_id":id, "head":Cursor::default()})
}

#[tokio::test]
async fn read_needs_ack_active_attachment_and_a_single_use_bind() -> TestResult {
    for enabled in [false, true] {
        let mut rig = open(enabled).await?;
        assert!(
            call(&mut rig, METHOD_PLAN_STATUS, bind("root"))
                .await?
                .error
                .is_some()
        );
        assert!(
            call(
                &mut rig,
                METHOD_SESSION_ATTACH,
                json!({"session_id":"root"})
            )
            .await?
            .error
            .is_none()
        );
        let mut inspect = bind("root");
        inspect["expected_binding"] = json!("a".repeat(64));
        let mut oversized = bind("root");
        oversized["expected_binding"] = json!("a".repeat(4097));
        assert!(
            call(&mut rig, METHOD_PLAN_STATUS, oversized)
                .await?
                .error
                .is_some()
        );
        assert!(
            call(&mut rig, METHOD_PLAN_STATUS, inspect.clone())
                .await?
                .error
                .is_some()
        );
        let bound = call(&mut rig, METHOD_PLAN_STATUS, bind("root")).await?;
        if !enabled {
            assert!(bound.error.is_some());
            continue;
        }
        let receipt = bound.result.ok_or("bind refused")?;
        assert!(receipt.get("plan").is_none());
        let mut stale = inspect.clone();
        stale["head"]["live"] = json!(1);
        assert!(
            call(&mut rig, METHOD_PLAN_STATUS, stale)
                .await?
                .error
                .is_some()
        );
        let observed = call(&mut rig, METHOD_PLAN_STATUS, inspect.clone()).await?;
        assert_eq!(
            observed.result.ok_or("observation refused")?["plan"]["revision"],
            3
        );
        assert!(
            call(&mut rig, METHOD_PLAN_STATUS, inspect.clone())
                .await?
                .error
                .is_some()
        );
        assert!(
            call(&mut rig, METHOD_PLAN_STATUS, bind("root"))
                .await?
                .error
                .is_none()
        );
        assert!(
            call(
                &mut rig,
                METHOD_SESSION_ATTACH,
                json!({"session_id":"root"})
            )
            .await?
            .error
            .is_none()
        );
        assert!(
            call(&mut rig, METHOD_PLAN_STATUS, inspect)
                .await?
                .error
                .is_some()
        );
    }
    Ok(())
}

#[tokio::test]
async fn delivery_rechecks_the_bind_even_before_returning_its_alias() -> TestResult {
    let mut rig = open(true).await?;
    assert!(
        call(
            &mut rig,
            METHOD_SESSION_ATTACH,
            json!({"session_id":"revoked"})
        )
        .await?
        .error
        .is_none()
    );
    rig.client
        .send(request("bind", METHOD_PLAN_STATUS, bind("revoked"))?)
        .await?;
    let end = tokio::time::timeout(Duration::from_secs(5), rig.server).await??;
    assert!(matches!(end, ConnectionEnd::Closed(_)));
    Ok(())
}
