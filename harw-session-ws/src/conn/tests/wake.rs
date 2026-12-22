use super::*;
use crate::{
    conn::{ConnectionAdmission, serve_admitted_connection_until},
    dispatch::{Dispatched, dispatch_ports, wake},
};
use harw_protocol::{
    channel::DOMAIN_WIRE_MINOR,
    dod::{MAX_WAKE_MESSAGE_BYTES, WakeReply, WakeRequest},
    methods::METHOD_DOD_WAKE,
    session_wire::features::{DOD_READ_V1, DOD_WAKE_V1},
};
use serde_json::{Value, json};
use std::{future::Future, pin::Pin, task::Poll};

const TOKEN: &str = "test.registration-token:0123456789";

fn offer() -> Value {
    json!({
        "client_label": "wake-test", "wire_minor": DOMAIN_WIRE_MINOR,
        "requested_caps": ClientCaps::OBSERVE, "features": [DOD_WAKE_V1],
    })
}

fn register(revision: u64) -> Value {
    json!({"kind":"register", "expected_authority":"a".repeat(64), "expected_revision":revision, "token":TOKEN})
}

fn envelope(method: &str, params: Value) -> RequestEnvelope {
    RequestEnvelope {
        jsonrpc: "2.0".into(),
        id: "c1".into(),
        method: method.into(),
        params,
        protocol: ProtocolVersion::default(),
    }
}

#[derive(Default)]
struct Registration {
    hellos: AtomicUsize,
    calls: AtomicUsize,
    writes: AtomicUsize,
    revoke: AtomicBool,
    corrupt_ack: AtomicBool,
    pause: AtomicBool,
    entered: Notify,
    resume: Notify,
}

macro_rules! unrelated {
    ($name:ident($($arg:ty),*) -> $reply:ty) => {
        fn $name(&self $(, _: $arg)*) -> PortFuture<'_, $reply> {
            panic!("unrelated operation reached the wake port")
        }
    };
}

impl SessionPort for Registration {
    fn hello(&self, mut params: HelloParams) -> PortFuture<'_, HelloAck> {
        self.hellos.fetch_add(1, Ordering::SeqCst);
        if self.corrupt_ack.load(Ordering::SeqCst) {
            params.features.push(DOD_READ_V1.into());
        }
        Box::pin(async move {
            Ok(HelloAck {
                granted: ClientCaps::OBSERVE,
                wire_minor: params.wire_minor,
                features: params.features,
                host_epoch: 7,
            })
        })
    }

    fn dod_wake(&self, query: WakeRequest) -> PortFuture<'_, WakeReply> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if self.pause.load(Ordering::SeqCst) {
                self.entered.notify_one();
                self.resume.notified().await;
            }
            match query {
                WakeRequest::Inspect | WakeRequest::InspectStanding => Ok(WakeReply {
                    authority: "a".repeat(64),
                    revision: 0,
                    expires_unix: None,
                }),
                WakeRequest::Register {
                    expected_revision: 0,
                    ..
                }
                | WakeRequest::RegisterStanding {
                    expected_revision: 0,
                    ..
                } => Ok(WakeReply {
                    authority: "a".repeat(64),
                    revision: 1,
                    expires_unix: Some(jiff::Timestamp::now().as_second() + 60),
                }),
                // Simulate a provider returning untrusted detail in an error.
                WakeRequest::Register { token, .. }
                | WakeRequest::RegisterStanding { token, .. } => Err(PortError::Denied(token)),
                WakeRequest::Withdraw { .. } => Ok(WakeReply {
                    authority: "a".repeat(64),
                    revision: 2,
                    expires_unix: None,
                }),
            }
        })
    }

    fn while_dod_wake_current(
        &self,
        write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        if self.revoke.load(Ordering::SeqCst) {
            return Err(PortError::Revoked);
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        write()
    }

    unrelated!(list() -> Vec<SessionSummary>);
    unrelated!(create(CreateParams) -> SessionSummary);
    unrelated!(attach(AttachParams) -> (AttachAck, Box<dyn FrameSource>));
    unrelated!(detach(SessionId) -> ());
    unrelated!(history(HistoryParams) -> Vec<FrameEnvelope>);
    unrelated!(submit(SubmitParams) -> SubmitResult);
    unrelated!(interrupt(InterruptParams) -> ());
    unrelated!(resume(SessionId) -> ());
    unrelated!(close(SessionId) -> ());
    unrelated!(respond(ApprovalRespondParams) -> RespondResult);
    unrelated!(set_model(SetModelParams) -> ());
    unrelated!(set_mode(SetModeParams) -> ());
    unrelated!(set_effort(SetEffortParams) -> ());
}

#[tokio::test]
async fn generic_dispatch_and_oversized_envelopes_cannot_reach_the_provider() -> TestResult {
    let port = Arc::new(Registration::default());
    let ports = Ports::session_only(port.clone());
    for (method, params) in [
        (METHOD_SESSION_HELLO, offer()),
        (METHOD_DOD_WAKE, register(0)),
    ] {
        let query = envelope(method, params);
        let text = serde_json::to_string(&query)? + &" ".repeat(MAX_WAKE_MESSAGE_BYTES);
        assert!(matches!(
            crate::codec::decode(Message::text(text), &WsLimits::default()),
            Err(crate::codec::CodecError::TooBig)
        ));
        let Dispatched::Response(reply) = dispatch_ports(&ports, ClientCaps::OBSERVE, query).await
        else {
            return Err("unscoped registration accepted".into());
        };
        assert!(reply.error.is_some());
        assert!(!serde_json::to_string(&reply)?.contains(TOKEN));
    }
    assert_eq!(port.hellos.load(Ordering::SeqCst), 0);
    assert_eq!(port.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn errors_are_fixed_and_the_socket_guard_rechecks_each_poll() -> TestResult {
    let port = Arc::new(Registration::default());
    for (params, code) in [
        (
            json!({"kind":"inspect", "token":TOKEN}),
            error_codes::INVALID_PARAMS,
        ),
        (json!({"kind":TOKEN}), error_codes::INVALID_PARAMS),
        (
            json!({"kind":"register","token":"invalid", "expected_authority":"a".repeat(64), "expected_revision":0}),
            error_codes::INVALID_PARAMS,
        ),
        (register(1), error_codes::DENIED),
        (
            json!({"kind":"withdraw","expected_authority":"a".repeat(64),"expected_revision":7}),
            error_codes::INTERNAL,
        ),
    ] {
        let query = envelope(METHOD_DOD_WAKE, params);
        let Dispatched::Response(reply) = wake::execute(port.clone(), query).await else {
            return Err("unexpected successful wake reply".into());
        };
        assert!(!serde_json::to_string(&reply)?.contains(TOKEN));
        assert_eq!(reply.error.map(|error| error.code), Some(code));
    }
    assert_eq!(port.calls.load(Ordering::SeqCst), 2);
    let query = envelope(METHOD_DOD_WAKE, register(0));
    let Dispatched::GuardedResponse { response, guard } = wake::execute(port.clone(), query).await
    else {
        return Err("missing wake reply guard".into());
    };
    assert!(!serde_json::to_string(&response)?.contains(TOKEN));
    assert!(matches!(
        guard.poll(|| Poll::<()>::Pending),
        Ok(Poll::Pending)
    ));
    port.revoke.store(true, Ordering::SeqCst);
    assert!(matches!(
        guard.poll(|| -> Poll<()> { panic!("wrote after revocation") }),
        Err(PortError::Revoked)
    ));
    assert_eq!(port.writes.load(Ordering::SeqCst), 1);
    Ok(())
}

struct Admission(bool);

impl ConnectionAdmission for Admission {
    fn authenticated_dod(&self) -> bool {
        self.0
    }
    fn admit_request(&self) -> Result<(), CloseReason> {
        Ok(())
    }
    fn admit_reply(&self) -> Result<(), CloseReason> {
        Ok(())
    }
    fn retired(&self) -> Pin<Box<dyn Future<Output = CloseReason> + Send + '_>> {
        Box::pin(std::future::pending())
    }
}

struct Visit {
    client: WebSocketStream<tokio::io::DuplexStream>,
    port: Arc<Registration>,
    server: tokio::task::JoinHandle<ConnectionEnd>,
}

impl Visit {
    async fn new(authenticated: bool, bound: bool) -> Self {
        let (client, server) = tokio::io::duplex(8192);
        let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let port = Arc::new(Registration::default());
        let mut ports = Ports::session_only(port.clone());
        if bound {
            ports = ports.with_dod_carrier(|_| {});
        }
        let server = tokio::spawn(serve_admitted_connection_until(
            server,
            ports,
            WsLimits::default(),
            Arc::new(Admission(authenticated)),
        ));
        Self {
            client,
            port,
            server,
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> TestResult<ResponseEnvelope> {
        self.client.send(request("c1", method, params)?).await?;
        response(&mut self.client).await
    }
}

#[tokio::test]
async fn even_an_unrestricted_method_table_cannot_offer_wake_without_admission_and_gate()
-> TestResult {
    for (authenticated, bound) in [(false, true), (true, false), (true, true)] {
        if authenticated && bound && cfg!(feature = "private-payload-logs") {
            continue;
        }
        let mut visit = Visit::new(authenticated, bound).await;
        assert!(
            visit
                .call(METHOD_SESSION_HELLO, offer())
                .await?
                .error
                .is_some()
        );
        assert!(
            visit
                .call(METHOD_DOD_WAKE, register(0))
                .await?
                .error
                .is_some()
        );
        assert_eq!(visit.port.hellos.load(Ordering::SeqCst), 0);
        assert_eq!(visit.port.calls.load(Ordering::SeqCst), 0);
        drop(visit.client);
        let _ = visit.server.await?;
    }
    Ok(())
}

#[cfg(feature = "private-payload-logs")]
mod authenticated {
    use super::*;
    use harw_protocol::methods::{
        METHOD_DOD_ASK_ANSWER, METHOD_DOD_ASK_RECEIPT, METHOD_DOD_OVERVIEW, METHOD_DOD_SNAPSHOT,
    };

    #[tokio::test]
    async fn mixed_or_downgraded_hello_retires_the_visit_before_a_write() -> TestResult {
        for bad_ack in [false, true] {
            let mut visit = Visit::new(true, true).await;
            let mut hello = offer();
            if bad_ack {
                visit.port.corrupt_ack.store(true, Ordering::SeqCst);
            } else {
                hello["features"] = json!([DOD_WAKE_V1, DOD_READ_V1]);
            }
            visit
                .client
                .send(request("h", METHOD_SESSION_HELLO, hello)?)
                .await?;
            if !bad_ack {
                assert!(response(&mut visit.client).await?.error.is_some());
            }
            assert!(
                matches!(receive(&mut visit.client).await?, Received::Closed(Some(code))
                if code == CloseReason::ProtocolError.code())
            );
            assert_eq!(
                visit.server.await?,
                ConnectionEnd::Closed(CloseReason::ProtocolError)
            );
            assert_eq!(
                visit.port.hellos.load(Ordering::SeqCst),
                usize::from(bad_ack)
            );
            assert_eq!(visit.port.calls.load(Ordering::SeqCst), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_reads_and_wake_requests_never_share_a_negotiation() -> TestResult {
        let mut read = Visit::new(true, true).await;
        let mut hello = offer();
        hello["features"] = json!([DOD_READ_V1]);
        assert!(
            read.call(METHOD_SESSION_HELLO, hello)
                .await?
                .error
                .is_none()
        );
        assert!(
            read.call(METHOD_DOD_WAKE, register(0))
                .await?
                .error
                .is_some()
        );
        assert_eq!(read.port.calls.load(Ordering::SeqCst), 0);
        let mut visit = Visit::new(true, true).await;
        assert!(
            visit
                .call(METHOD_SESSION_HELLO, offer())
                .await?
                .error
                .is_none()
        );
        for method in [
            METHOD_DOD_SNAPSHOT,
            METHOD_DOD_OVERVIEW,
            METHOD_DOD_ASK_ANSWER,
            METHOD_DOD_ASK_RECEIPT,
            METHOD_SESSION_HELLO,
            METHOD_SESSION_LIST,
        ] {
            let denied = visit.call(method, json!({})).await?;
            assert_eq!(
                denied.error.map(|error| error.code),
                Some(error_codes::METHOD_NOT_FOUND)
            );
        }
        for (params, revision) in [
            (json!({"kind":"inspect"}), 0),
            (register(0), 1),
            (
                json!({"kind":"withdraw","expected_authority":"a".repeat(64),"expected_revision":1}),
                2,
            ),
        ] {
            let reply = visit.call(METHOD_DOD_WAKE, params).await?;
            let value = reply.result.ok_or("response missing")?;
            assert_eq!(value["revision"], revision);
            assert_eq!(value["expires_unix"].is_number(), revision == 1);
            assert_eq!(value["authority"], "a".repeat(64));
            assert_eq!(value.as_object().ok_or("object expected")?.len(), 3);
        }
        assert_eq!(visit.port.calls.load(Ordering::SeqCst), 3);
        assert!(visit.port.writes.load(Ordering::SeqCst) >= 3);
        visit.port.revoke.store(true, Ordering::SeqCst);
        visit
            .client
            .send(request("c2", METHOD_DOD_WAKE, register(0))?)
            .await?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), visit.server).await??,
            ConnectionEnd::Closed(CloseReason::Revoked)
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_one_wake_operation_can_be_outstanding() -> TestResult {
        let mut visit = Visit::new(true, true).await;
        assert!(
            visit
                .call(METHOD_SESSION_HELLO, offer())
                .await?
                .error
                .is_none()
        );
        visit.port.pause.store(true, Ordering::SeqCst);
        visit
            .client
            .send(request("first", METHOD_DOD_WAKE, register(0))?)
            .await?;
        tokio::time::timeout(Duration::from_secs(2), visit.port.entered.notified()).await?;
        let busy = visit.call(METHOD_DOD_WAKE, register(0)).await?;
        assert_eq!(busy.error.map(|error| error.code), Some(error_codes::BUSY));
        visit.port.resume.notify_one();
        assert_eq!(response(&mut visit.client).await?.id, "first");
        assert_eq!(visit.port.calls.load(Ordering::SeqCst), 1);
        Ok(())
    }
}
