use super::*;
use harw_protocol::endpoint::{DiagnosticViewer, EndpointRef, FEATURE, METHOD, context};
use harw_types::{DeviceId, NodeId, TenantId};
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

struct Context(Arc<AtomicBool>);

impl AssistantPresentationPort for Context {
    fn presentation(
        &self,
        _: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn session_context_available(&self) -> bool {
        true
    }
    fn endpoint_available(&self) -> bool {
        true
    }

    fn session_context(
        &self,
        query: context::Request,
    ) -> PortFuture<'_, PrivateResponse<context::Reply>> {
        let live = Arc::clone(&self.0);
        Box::pin(async move {
            let value = context::Reply {
                viewer: DiagnosticViewer {
                    tenant: TenantId::new(),
                    node: NodeId::new(),
                    device: DeviceId::new(),
                    membership_revision: 4,
                    key_fingerprint: [1; 32],
                },
                target: EndpointRef {
                    node: NodeId::new(),
                    grant_revision: 5,
                    runtime_epoch: 7,
                    route_epoch: 6,
                },
                session: query.session,
                remaining_ms: 15_000,
                observation: Default::default(),
            };
            let guard = PrivateResponseGuard::new(move |write| {
                if !live.load(Ordering::Acquire) {
                    return Err(PortError::Revoked);
                }
                write()
            });
            Ok(PrivateResponse { value, guard })
        })
    }
}

fn open(live: &Arc<AtomicBool>) -> TestResult<Ports> {
    Ok(Ports::assistant_with_carrier_gate(
        Arc::new(FakePort::new(false)?),
        Arc::new(Context(Arc::clone(live))),
        |_| {},
    ))
}

async fn hello(ports: &Ports, features: &[&str], caps: ClientCaps) -> TestResult<ResponseEnvelope> {
    let params = json!({
        "client_label":"fixture", "wire_minor":1, "features":features, "requested_caps":caps,
    });
    plain(
        dispatch_ports(
            ports,
            ClientCaps::NONE,
            request(METHOD_SESSION_HELLO, params),
        )
        .await,
    )
}

#[tokio::test]
async fn context_requires_its_own_observe_only_hello_one_read_and_guard() -> TestResult {
    let live = Arc::new(AtomicBool::new(true));
    let context = || {
        request(
            context::METHOD,
            json!({"runtime_epoch":7,"session":"creator"}),
        )
    };
    let caps = ClientCaps::OBSERVE;
    for (features, caps) in [
        (vec![FEATURE, context::FEATURE], caps),
        (vec![context::FEATURE], ASSISTANT_SUBMIT_CAPS),
    ] {
        assert!(hello(&open(&live)?, &features, caps).await?.error.is_some());
    }
    let general = open(&live)?;
    assert!(hello(&general, &[FEATURE], caps).await?.error.is_none());
    assert!(
        plain(dispatch_ports(&general, caps, context()).await)?
            .error
            .is_some()
    );
    let specific = open(&live)?;
    let ack = hello(&specific, &[context::FEATURE], caps).await?;
    assert_eq!(
        ack.result.ok_or("no acknowledgement")?["features"],
        json!([context::FEATURE])
    );
    assert!(
        plain(dispatch_ports(&specific, caps, request(METHOD, json!({}))).await)?
            .error
            .is_some()
    );
    let Dispatched::GuardedResponse { response, guard } =
        dispatch_ports(&specific, caps, context()).await
    else {
        return Err("missing guarded response".into());
    };
    assert_eq!(response.result.ok_or("no context")?["session"], "creator");
    live.store(false, Ordering::Release);
    assert!(matches!(
        guard.poll(|| Poll::Ready(())),
        Err(PortError::Revoked)
    ));
    live.store(true, Ordering::Release);
    assert!(
        plain(dispatch_ports(&specific, caps, context()).await)?
            .error
            .is_some()
    );
    Ok(())
}
