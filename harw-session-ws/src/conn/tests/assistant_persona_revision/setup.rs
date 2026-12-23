//! Exercise the real scoped socket using the same carrier rig as Persona.
use super::*;
use harw_protocol::{
    channel::{
        ASSISTANT_SETUP_FEATURE as SETUP, ASSISTANT_SETUP_PROPOSAL_FEATURE as PROPOSAL,
        ASSISTANT_SETUP_PROPOSAL_MINOR as PROPOSAL_MINOR,
    },
    methods::METHOD_ASSISTANT_SETUP as GET,
    uia::{AssistantSetupReply, AssistantSetupRequest},
};

pub(super) fn read(
    reader: &Reader,
    request: AssistantSetupRequest,
) -> PortFuture<'_, PrivateResponse<AssistantSetupReply>> {
    reader.reads.fetch_add(1, Ordering::Relaxed);
    Box::pin(async move {
        let mode = reader.mode;
        let mut value = AssistantSetupReply {
            instance: request.instance,
            definition: request.definition,
            config_revision: request.config_revision,
            grant_revision: NonZeroU64::MIN,
            checked_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at: jiff::Timestamp::MAX,
            handoff: None,
        };
        match mode {
            Mode::Mismatch => value.definition.digest = ContentDigest::of(b"changed"),
            Mode::Refuse => return Err(PortError::Denied("private detail".into())),
            Mode::Withdraw => reader.available.store(false, Ordering::Release),
            _ => {}
        }
        let writes = reader.writes.clone();
        Ok(PrivateResponse {
            value,
            guard: PrivateResponseGuard::new(move |write| {
                if mode == Mode::RevokeAtWrite {
                    return Err(PortError::Revoked);
                }
                writes.fetch_add(1, Ordering::Relaxed);
                write()
            }),
        })
    })
}

async fn setup_visit(mode: Mode) -> TestResult<Rig> {
    let mut rig = connect(mode, ClientCaps::OBSERVE, true).await;
    let mut offer = hello();
    offer["features"] = json!([SETUP]);
    let response = call(&mut rig.client, METHOD_SESSION_HELLO, offer).await?;
    let ack: HelloAck = serde_json::from_value(response.result.ok_or("hello")?)?;
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    assert_eq!(ack.features, vec![SETUP]);
    Ok(rig)
}

#[tokio::test]
async fn setup_proposal_field_requires_the_extended_setup_ack() -> TestResult {
    let mut params = json!(selector()?);
    params["include_proposal"] = json!(true);
    let mut historical = setup_visit(Mode::Base).await?;
    refused(
        call(&mut historical.client, GET, params.clone()).await?,
        error_codes::INVALID_PARAMS,
    );
    assert_eq!(historical.reader.reads.load(Ordering::Relaxed), 0);
    refused(
        call(&mut historical.client, GET, json!(selector()?)).await?,
        error_codes::DENIED,
    );

    let mut rig = connect(Mode::Base, ClientCaps::OBSERVE, true).await;
    let mut offer = hello();
    offer["features"] = json!([SETUP]);
    offer["wire_minor"] = json!(PROPOSAL_MINOR);
    let response = call(&mut rig.client, METHOD_SESSION_HELLO, offer).await?;
    let ack: HelloAck = serde_json::from_value(response.result.ok_or("hello")?)?;
    assert_eq!(ack.features, vec![SETUP, PROPOSAL]);
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    assert_eq!(ack.wire_minor, PROPOSAL_MINOR);
    let answer = call(&mut rig.client, GET, params).await?;
    assert!(answer.result.is_some());
    assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn setup_is_an_isolated_one_query_visit_even_after_invalid_input() -> TestResult {
    let params = json!(selector()?);
    let mut mixed = connect(Mode::Base, ClientCaps::OBSERVE, true).await;
    let mut offer = hello();
    offer["features"] = json!([SETUP, FEATURE]);
    refused(
        call(&mut mixed.client, METHOD_SESSION_HELLO, offer).await?,
        error_codes::DENIED,
    );
    let mut rig = setup_visit(Mode::Base).await?;
    let mut invalid = params.clone();
    invalid["device"] = json!("foreign");
    refused(
        call(&mut rig.client, GET, invalid).await?,
        error_codes::INVALID_PARAMS,
    );
    refused(
        call(&mut rig.client, GET, params.clone()).await?,
        error_codes::DENIED,
    );
    assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 0);
    let mut rig = setup_visit(Mode::Base).await?;
    let answer = call(&mut rig.client, GET, params.clone()).await?;
    let reply: AssistantSetupReply = serde_json::from_value(answer.result.ok_or("no setup")?)?;
    reply.validate_for(&serde_json::from_value(params.clone())?)?;
    assert!(reply.handoff.is_none());
    refused(
        call(&mut rig.client, GET, params).await?,
        error_codes::DENIED,
    );
    assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn setup_fails_closed_at_provider_and_final_socket_poll() -> TestResult {
    let params = json!(selector()?);
    for (mode, code) in [
        (Mode::Mismatch, error_codes::NOT_FOUND),
        (Mode::Withdraw, error_codes::DENIED),
        (Mode::Refuse, error_codes::DENIED),
    ] {
        let mut rig = setup_visit(mode).await?;
        let answer = call(&mut rig.client, GET, params.clone()).await?;
        assert!(!serde_json::to_string(&answer)?.contains("private detail"));
        refused(answer, code);
        assert_eq!(rig.reader.writes.load(Ordering::Relaxed), 0);
    }
    let mut rig = setup_visit(Mode::RevokeAtWrite).await?;
    rig.client.send(request("revoked", GET, params)?).await?;
    let end = tokio::time::timeout(Duration::from_secs(2), rig.server).await??;
    assert_eq!(end, ConnectionEnd::Closed(CloseReason::Revoked));
    assert_eq!(rig.reader.writes.load(Ordering::Relaxed), 0);
    Ok(())
}
