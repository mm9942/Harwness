//! Mutually exclusive endpoint feature. The authenticated reader owns
//! membership, exact grants, expiry and delivery authorization.
use super::*;
use harw_protocol::{
    endpoint::{EndpointRequest, FEATURE, FEATURE_V2, V2_MINOR, context},
    session_wire::{HelloAck, SESSION_WIRE_MINOR},
};

pub(super) fn offered(params: &HelloParams) -> bool {
    params
        .features
        .iter()
        .any(|name| name == FEATURE || name == context::FEATURE)
}

pub(super) fn unavailable(id: String) -> ResponseEnvelope {
    error_response(id, error_codes::DENIED, "Endpoint diagnostics unavailable")
}

pub(super) async fn hello(
    session: &dyn SessionPort,
    carrier: &AssistantCarrier,
    mut params: HelloParams,
) -> Result<HelloAck, PortError> {
    let context = params.features.as_slice() == [context::FEATURE];
    let available = || {
        if context {
            carrier.reader.session_context_available()
        } else {
            carrier.reader.endpoint_available()
        }
    };
    if !offered(&params)
        || params.features.len() != 1
        || params.requested_caps != Some(ClientCaps::OBSERVE)
        || carrier.bind_gate.is_none()
        || !available()
    {
        return Err(PortError::Denied("Endpoint diagnostics unavailable".into()));
    }
    params.features.clear();
    // A second offered name is refused above. The minor alone offers v2.
    let offered_v2 = !context && params.wire_minor >= V2_MINOR;
    params.wire_minor = params.wire_minor.min(SESSION_WIRE_MINOR);
    let mut ack = session.hello(params).await?;
    if ack.granted != ClientCaps::OBSERVE || !available() {
        return Err(PortError::Revoked);
    }
    let endpoint_v2 = offered_v2 && ack.wire_minor == SESSION_WIRE_MINOR;
    carrier
        .features
        .set(AssistantFeatures {
            endpoint: !context,
            endpoint_v2,
            session_context: context,
            ..AssistantFeatures::default()
        })
        .map_err(|_| PortError::Revoked)?;
    ack.features = vec![if context { context::FEATURE } else { FEATURE }.into()];
    if endpoint_v2 {
        ack.wire_minor = V2_MINOR;
        ack.features.push(FEATURE_V2.into());
    }
    Ok(ack)
}

pub(super) async fn read_context(
    carrier: &AssistantCarrier,
    id: String,
    params: Value,
) -> Dispatched {
    let unavailable = |id| Dispatched::Response(port_error(id, &PortError::NotFound));
    let Ok(request) = serde_json::from_value::<context::Request>(params) else {
        return unavailable(id);
    };
    if !request.valid()
        || !carrier.reader.session_context_available()
        || carrier.context_read.set(()).is_err()
    {
        return unavailable(id);
    }
    let Ok(PrivateResponse { value, guard }) =
        carrier.reader.session_context(request.clone()).await
    else {
        return unavailable(id);
    };
    if !carrier.reader.session_context_available() || !value.valid_for(&request) {
        return unavailable(id);
    }
    let response = encode(id, Ok(value));
    if response.error.is_none()
        && crate::codec::encode_response(&response)
            .is_ok_and(|message| message.len() <= MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES)
    {
        Dispatched::GuardedResponse { response, guard }
    } else {
        unavailable(response.id)
    }
}

pub(super) async fn execute(carrier: &AssistantCarrier, id: String, params: Value) -> Dispatched {
    let unavailable = |id| Dispatched::Response(port_error(id, &PortError::NotFound));
    let Ok(request) = serde_json::from_value::<EndpointRequest>(params) else {
        return unavailable(id);
    };
    if !request.valid()
        || !carrier.reader.endpoint_available()
        || (request.requires_v2()
            && !carrier
                .features
                .get()
                .is_some_and(|features| features.endpoint_v2))
    {
        return unavailable(id);
    }
    let Ok(PrivateResponse { value, guard }) = carrier.reader.endpoint(request.clone()).await
    else {
        return unavailable(id);
    };
    // A visit without v2 cannot parse the newer stages.
    let value = if carrier
        .features
        .get()
        .is_some_and(|features| features.endpoint_v2)
    {
        value
    } else {
        value.for_v1()
    };
    if !carrier.reader.endpoint_available() || !value.valid_for(&request) {
        return unavailable(id);
    }
    let response = encode(id, Ok(value));
    if response.error.is_none()
        && crate::codec::encode_response(&response)
            .is_ok_and(|message| message.len() <= MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES)
    {
        Dispatched::GuardedResponse { response, guard }
    } else {
        unavailable(response.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::{
        PortFuture,
        endpoint::{
            DiagnosticEvent, DiagnosticOperation, DiagnosticResult, DiagnosticStage, EndpointRef,
            EndpointResponse,
        },
    };
    use harw_types::NodeId;
    use std::sync::OnceLock;

    type TestResult<T = ()> = Result<T, String>;

    /// Answers a query with one page that ends in a provider milestone.
    struct Page;

    impl AssistantPresentationPort for Page {
        fn presentation(
            &self,
            _: AssistantInstanceId,
        ) -> PortFuture<'_, AssistantPresentationSnapshot> {
            Box::pin(async { Err(PortError::NotFound) })
        }

        fn endpoint_available(&self) -> bool {
            true
        }

        fn endpoint(
            &self,
            request: EndpointRequest,
        ) -> PortFuture<'_, PrivateResponse<EndpointResponse>> {
            Box::pin(async move {
                let EndpointRequest::Query { target, .. } = request else {
                    return Err(PortError::NotFound);
                };
                let event = |sequence, stage| DiagnosticEvent {
                    sequence,
                    elapsed_ms: sequence,
                    stage,
                };
                Ok(PrivateResponse {
                    value: EndpointResponse::Result {
                        target,
                        result: DiagnosticResult::Events {
                            cursor: 6,
                            dropped: 0,
                            gap: false,
                            remaining_secs: None,
                            events: vec![
                                event(5, DiagnosticStage::TurnStarted),
                                event(6, DiagnosticStage::ProviderRequestStarted),
                            ],
                        },
                    },
                    guard: PrivateResponseGuard::new(|send| send()),
                })
            })
        }
    }

    fn visit(endpoint_v2: bool) -> AssistantCarrier {
        AssistantCarrier {
            reader: Arc::new(Page),
            features: OnceLock::from(AssistantFeatures {
                endpoint: true,
                endpoint_v2,
                ..AssistantFeatures::default()
            }),
            cycle: cycle::Visit::default(),
            persona_read: OnceLock::new(),
            context_read: OnceLock::new(),
            inbox_read: OnceLock::new(),
            permissions_read: OnceLock::new(),
            setup_read: OnceLock::new(),
            workbench_read: OnceLock::new(),
            review_used: OnceLock::new(),
            settings_used: OnceLock::new(),
            exclusive: tokio::sync::Mutex::new(()),
            bind_gate: None,
        }
    }

    /// The cursor and the stages as the viewer receives them.
    async fn read(endpoint_v2: bool) -> TestResult<(u64, Vec<DiagnosticStage>)> {
        let params = serde_json::to_value(EndpointRequest::Query {
            target: EndpointRef {
                node: NodeId::new(),
                runtime_epoch: 1,
                grant_revision: 2,
                route_epoch: 3,
            },
            operation: DiagnosticOperation::Snapshot { after: 4 },
        })
        .map_err(|error| error.to_string())?;
        let Dispatched::GuardedResponse { response, .. } =
            execute(&visit(endpoint_v2), "page".into(), params).await
        else {
            return Err("missing guarded response".into());
        };
        let value = response.result.ok_or("missing page")?;
        let EndpointResponse::Result {
            result: DiagnosticResult::Events { cursor, events, .. },
            ..
        } = serde_json::from_value::<EndpointResponse>(value).map_err(|error| error.to_string())?
        else {
            return Err("not a page".into());
        };
        Ok((cursor, events.iter().map(|event| event.stage).collect()))
    }

    #[tokio::test]
    async fn only_a_v2_visit_receives_provider_milestones() -> TestResult {
        use DiagnosticStage::{ProviderRequestStarted, TurnStarted};
        assert_eq!(read(false).await?, (5, vec![TurnStarted]));
        assert_eq!(
            read(true).await?,
            (6, vec![TurnStarted, ProviderRequestStarted])
        );
        Ok(())
    }
}
