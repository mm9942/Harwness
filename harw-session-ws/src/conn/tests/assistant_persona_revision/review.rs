//! A one-shot review cannot expand into another review domain or an
//! unrelated Assistant method. Failure consumes the negotiated visit.
use super::*;
use harw_protocol::{
    channel::{
        ASSISTANT_LEARNING_FEATURE as LEARNING, ASSISTANT_MEMORY_FEATURE as MEMORY,
        MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    },
    methods::{
        METHOD_ASSISTANT_LEARNING as LEARN, METHOD_ASSISTANT_MEMORY as MEM,
        METHOD_ASSISTANT_OUTREACH as CONTACT, METHOD_ASSISTANT_PLANNING as PLAN,
        METHOD_ASSISTANT_SCHEDULING as SCHEDULE,
    },
    uia::{
        AssistantLearningAction as Action, AssistantLearningReply as Reply,
        AssistantLearningRequest as Query, AssistantLearningResult as Outcome,
    },
};

const CAPS: ClientCaps = ClientCaps {
    observe: true,
    steer: true,
    ..ClientCaps::NONE
};

pub(super) fn read(reader: &Reader, request: Query) -> PortFuture<'_, PrivateResponse<Reply>> {
    reader.reads.fetch_add(1, Ordering::Relaxed);
    Box::pin(async move {
        let value = Reply {
            instance: request.instance,
            definition: request.definition,
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            checked_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at: jiff::Timestamp::from_second(60).map_err(|_| PortError::NotFound)?,
            persona_revision: 2,
            result: if reader.mode == Mode::Mismatch {
                Outcome::Applied
            } else {
                Outcome::Pending { rows: vec![] }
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
    params["features"] = json!([LEARNING]);
    params["requested_caps"] = json!(CAPS);
    params
}

fn list() -> TestResult<Value> {
    let s = selector()?;
    Ok(json!(Query {
        instance: s.instance,
        definition: s.definition,
        config_revision: s.config_revision,
        grant_revision: NonZeroU64::MIN,
        action: Action::List
    }))
}

async fn authenticated(mode: Mode) -> TestResult<Rig> {
    let mut rig = connect(mode, CAPS, true).await;
    let reply = call(&mut rig.client, METHOD_SESSION_HELLO, offer()).await?;
    let ack: HelloAck = serde_json::from_value(reply.result.ok_or("no hello")?)?;
    assert_eq!(ack.granted, CAPS);
    assert_eq!(ack.features, vec![LEARNING]);
    Ok(rig)
}

#[tokio::test]
async fn negotiated_review_replies_once_with_guarded_result() -> TestResult {
    let mut rig = authenticated(Mode::Base).await?;
    let query = list()?;
    let reply = call(&mut rig.client, LEARN, query.clone()).await?;
    let answer: Reply = serde_json::from_value(reply.result.ok_or("no learning result")?)?;
    answer.validate_for(&serde_json::from_value(query.clone())?)?;
    refused(
        call(&mut rig.client, LEARN, query).await?,
        error_codes::DENIED,
    );
    assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 1);
    assert!(rig.reader.writes.load(Ordering::Relaxed) > 0);
    Ok(())
}

#[tokio::test]
async fn no_mixed_or_passive_or_detached_review_hello() -> TestResult {
    for features in [
        json!([LEARNING, FEATURE]),
        json!([MEMORY, LEARNING]),
        json!([LEARNING, ASSISTANT_PRESENTATION_FEATURE]),
        json!([LEARNING, LEARNING]),
    ] {
        let mut rig = connect(Mode::Base, CAPS, true).await;
        let mut offered = offer();
        offered["features"] = features;
        refused(
            call(&mut rig.client, METHOD_SESSION_HELLO, offered).await?,
            error_codes::DENIED,
        );
    }
    for (caps, bound) in [(ClientCaps::OBSERVE, true), (CAPS, false)] {
        let mut rig = connect(Mode::Base, CAPS, bound).await;
        let mut offered = offer();
        offered["requested_caps"] = json!(caps);
        refused(
            call(&mut rig.client, METHOD_SESSION_HELLO, offered).await?,
            error_codes::DENIED,
        );
        assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 0);
    }
    Ok(())
}

#[tokio::test]
async fn invalid_attempts_spend_visit_and_wrong_reply_never_writes() -> TestResult {
    for foreign in [MEM, PLAN, CONTACT, SCHEDULE, READ] {
        let mut rig = authenticated(Mode::Base).await?;
        refused(
            call(&mut rig.client, foreign, list()?).await?,
            error_codes::DENIED,
        );
        refused(
            call(&mut rig.client, LEARN, list()?).await?,
            error_codes::DENIED,
        );
        assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 0);
    }
    let mut rig = authenticated(Mode::Base).await?;
    let mut malformed = list()?;
    malformed["source"] = json!("must not reach port");
    refused(
        call(&mut rig.client, LEARN, malformed).await?,
        error_codes::INVALID_PARAMS,
    );
    refused(
        call(&mut rig.client, LEARN, list()?).await?,
        error_codes::DENIED,
    );
    assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 0);
    let mut rig = authenticated(Mode::Mismatch).await?;
    assert!(
        call(&mut rig.client, LEARN, list()?)
            .await?
            .result
            .is_none()
    );
    assert_eq!(rig.reader.writes.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn frame_maximum_is_local_to_each_explicit_review_method() -> TestResult {
    let mut limits = WsLimits::default();
    limits.max_message_bytes = 2 * MAX_ASSISTANT_REVIEW_MESSAGE_BYTES;
    for method in [LEARN, MEM, PLAN, CONTACT, SCHEDULE] {
        let mut frame = request("probe", method, json!({}))?
            .into_text()?
            .to_string();
        frame.push_str(&" ".repeat(MAX_ASSISTANT_REVIEW_MESSAGE_BYTES + 1 - frame.len()));
        assert!(matches!(
            crate::codec::decode(Message::text(frame), &limits),
            Err(crate::codec::CodecError::TooBig)
        ));
    }
    Ok(())
}
