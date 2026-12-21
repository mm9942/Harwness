//! Scoped notebook traffic must not widen chat or setup calls.
use super::*;
use harw_protocol::{
    channel::{ASSISTANT_WORKBENCH_FEATURE as WORKBENCH, MAX_ASSISTANT_WORKBENCH_MESSAGE_BYTES},
    methods::METHOD_ASSISTANT_WORKBENCH as EDIT,
    uia::{
        ASSISTANT_NOTE_BYTES, AssistantWorkbenchAction, AssistantWorkbenchReply,
        AssistantWorkbenchRequest, AssistantWorkbenchResult, MAX_ASSISTANT_SUBMIT_MESSAGE_BYTES,
    },
};

const CAPS: ClientCaps = ClientCaps {
    observe: true,
    steer: true,
    ..ClientCaps::NONE
};

pub(super) fn execute(
    reader: &Reader,
    request: AssistantWorkbenchRequest,
) -> PortFuture<'_, PrivateResponse<AssistantWorkbenchReply>> {
    reader.reads.fetch_add(1, Ordering::Relaxed);
    Box::pin(async move {
        let AssistantWorkbenchAction::Save { id, expected, .. } = request.action else {
            return Err(PortError::NotFound);
        };
        let value = AssistantWorkbenchReply {
            instance: request.instance,
            definition: request.definition,
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or(PortError::Revoked)?,
            writable: true,
            checked_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at: jiff::Timestamp::MAX,
            result: AssistantWorkbenchResult::Saved {
                id,
                revision: expected + 1,
                current_revision: expected + 1,
                replay: false,
                deleted: false,
            },
        };
        let writes = reader.writes.clone();
        Ok(PrivateResponse {
            value,
            guard: PrivateResponseGuard::new(move |write| {
                writes.fetch_add(1, Ordering::Relaxed);
                write()
            }),
        })
    })
}

fn offer() -> Value {
    let mut params = hello();
    params["features"] = json!([WORKBENCH]);
    params["requested_caps"] = json!(CAPS);
    params
}

fn save() -> TestResult<Value> {
    let mut params = json!(selector()?);
    params["grant_revision"] = json!(1);
    params["sharing_revision"] = json!(2);
    params["action"] =
        json!({"kind":"save","id":"n","expected":0,"text":"\"".repeat(ASSISTANT_NOTE_BYTES)});
    Ok(params)
}

#[tokio::test]
async fn notebook_requires_its_own_visit_and_does_not_authorize_another_edit() -> TestResult {
    let mut rig = connect(Mode::Base, CAPS, true).await;
    let mut downgraded = offer();
    downgraded["requested_caps"] = json!(ClientCaps::OBSERVE);
    refused(
        call(&mut rig.client, METHOD_SESSION_HELLO, downgraded).await?,
        error_codes::DENIED,
    );
    let response = call(&mut rig.client, METHOD_SESSION_HELLO, offer()).await?;
    let ack: HelloAck = serde_json::from_value(response.result.ok_or("no hello")?)?;
    assert_eq!(ack.features, vec![WORKBENCH]);
    assert_eq!(ack.granted, CAPS);
    let params = save()?;
    assert!(request("notebook", EDIT, params.clone())?.len() > MAX_ASSISTANT_SUBMIT_MESSAGE_BYTES);
    let answer = call(&mut rig.client, EDIT, params.clone()).await?;
    let result: AssistantWorkbenchReply =
        serde_json::from_value(answer.result.ok_or("no receipt")?)?;
    result.validate_for(&serde_json::from_value(params.clone())?)?;
    refused(
        call(&mut rig.client, EDIT, params).await?,
        error_codes::DENIED,
    );
    assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn notebook_method_alone_admits_the_larger_request_budget() -> TestResult {
    let mut limits = WsLimits::default();
    limits.max_message_bytes = MAX_ASSISTANT_WORKBENCH_MESSAGE_BYTES * 2;
    for (method, limit) in [
        (METHOD_ASSISTANT_SUBMIT, MAX_ASSISTANT_SUBMIT_MESSAGE_BYTES),
        (EDIT, MAX_ASSISTANT_WORKBENCH_MESSAGE_BYTES),
        (READ, LIMIT),
    ] {
        let mut frame = request("probe", method, json!({}))?
            .into_text()?
            .to_string();
        frame.push_str(&" ".repeat(limit + 1 - frame.len()));
        assert!(matches!(
            crate::codec::decode(Message::text(frame), &limits),
            Err(crate::codec::CodecError::TooBig)
        ));
    }
    Ok(())
}
