//! An endpoint visit cannot be negotiated as an ordinary session, mixed
//! with an Assistant, or used to smuggle unrecognized application fields.
use super::*;
use crate::{
    dispatch::AssistantPresentationPort,
    response_guard::{PrivateResponse, PrivateResponseGuard},
};
use harw_protocol::{
    channel::{ASSISTANT_PRESENTATION_FEATURE, ClientChannel},
    endpoint::{EndpointRequest, EndpointResponse, FEATURE, METHOD},
    uia::{AssistantInstanceId, AssistantPresentationSnapshot},
};
use serde_json::{Value, json};

struct Reader(Arc<AtomicUsize>);

impl AssistantPresentationPort for Reader {
    fn presentation(
        &self,
        _: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(async { Err(PortError::NotFound) })
    }
    fn presentation_available(&self) -> bool {
        false
    }
    fn endpoint_available(&self) -> bool {
        true
    }
    fn endpoint(
        &self,
        request: EndpointRequest,
    ) -> PortFuture<'_, PrivateResponse<EndpointResponse>> {
        let issued = Arc::clone(&self.0);
        Box::pin(async move {
            let EndpointRequest::Invite { .. } = request else {
                return Err(PortError::Denied("private".into()));
            };
            Ok(PrivateResponse {
                value: EndpointResponse::Invited,
                guard: PrivateResponseGuard::new(move |send| {
                    issued.fetch_add(1, Ordering::AcqRel);
                    send()
                }),
            })
        })
    }
}

type Client = WebSocketStream<tokio::io::DuplexStream>;
async fn call(client: &mut Client, method: &str, params: Value) -> TestResult<ResponseEnvelope> {
    client.send(request("endpoint", method, params)?).await?;
    Ok(response(client).await?)
}

#[tokio::test]
async fn only_the_bound_observation_visit_can_invoke_the_endpoint() -> TestResult {
    let offer = json!({"client_label":"fixture","wire_minor":1,"features":[FEATURE],"requested_caps":ClientCaps::OBSERVE});
    let mut regular = harness(WsLimits::default(), 0, 1).await;
    assert!(
        call(&mut regular.client, METHOD_SESSION_HELLO, offer.clone())
            .await?
            .error
            .is_some()
    );

    let (client, server) = tokio::io::duplex(16 * 1024);
    let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let session = Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: ClientCaps::OBSERVE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let issued = Arc::new(AtomicUsize::new(0));
    let ports =
        Ports::assistant_with_carrier_gate(session, Arc::new(Reader(Arc::clone(&issued))), |_| {});
    let (_retire, live) = watch::channel(false);
    let task = tokio::spawn(crate::conn::serve_admitted_scoped_connection_until(
        server,
        ports,
        WsLimits::default(),
        Arc::new(TestAdmission(live)),
        |method| ClientChannel::Endpoint.session_method_allowed(method),
    ));
    let mut mixed = offer.clone();
    mixed["features"] = json!([FEATURE, ASSISTANT_PRESENTATION_FEATURE]);
    assert!(
        call(&mut client, METHOD_SESSION_HELLO, mixed)
            .await?
            .error
            .is_some()
    );
    let mut elevated = offer.clone();
    elevated["requested_caps"] = json!(ClientCaps::OPERATE);
    assert!(
        call(&mut client, METHOD_SESSION_HELLO, elevated)
            .await?
            .error
            .is_some()
    );
    let hello = call(&mut client, METHOD_SESSION_HELLO, offer).await?;
    let ack: HelloAck = serde_json::from_value(hello.result.ok_or("hello")?)?;
    assert_eq!(ack.features, vec![FEATURE]);
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    assert!(
        call(&mut client, METHOD, json!({"request":"invite","code":7}))
            .await?
            .error
            .is_some()
    );
    assert!(
        call(
            &mut client,
            METHOD,
            json!({"request":"invite","code":1000000000000000u64,"device":"spoof"})
        )
        .await?
        .error
        .is_some()
    );
    let denial = call(&mut client, METHOD, json!({"request":"discover"})).await?;
    assert!(denial.error.is_some());
    assert!(!serde_json::to_string(&denial)?.contains("private"));
    assert_eq!(issued.load(Ordering::Acquire), 0);
    let accepted = call(
        &mut client,
        METHOD,
        json!(EndpointRequest::Invite {
            code: 1_000_000_000_000_000
        }),
    )
    .await?;
    assert_eq!(accepted.result, Some(json!(EndpointResponse::Invited)));
    assert!(issued.load(Ordering::Acquire) > 0);
    task.abort();
    Ok(())
}
