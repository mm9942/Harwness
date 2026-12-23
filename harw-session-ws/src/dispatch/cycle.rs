//! A single preview and confirmation on the dedicated Assistant carrier.

use std::sync::Mutex;

use harw_protocol::session_wire::HelloAck;

use super::*;

pub(super) fn offered(params: &HelloParams) -> bool {
    params
        .features
        .iter()
        .any(|name| name == ASSISTANT_CYCLE_START_FEATURE)
}

pub(super) fn unavailable(id: String) -> ResponseEnvelope {
    error_response(id, error_codes::DENIED, "Assistant cycle unavailable")
}

pub(super) async fn hello(
    session: &dyn SessionPort,
    carrier: &AssistantCarrier,
    mut params: HelloParams,
) -> Result<HelloAck, PortError> {
    let denied = || PortError::Denied("Assistant cycle unavailable".into());
    if params.features.len() != 1
        || params.requested_caps != Some(ASSISTANT_SUBMIT_CAPS)
        || carrier.bind_gate.is_none()
        || !carrier.reader.cycle_start_available()
    {
        return Err(denied());
    }
    params.features.clear();
    let mut ack = session.hello(params).await?;
    if ack.granted != ASSISTANT_SUBMIT_CAPS || !carrier.reader.cycle_start_available() {
        return Err(denied());
    }
    carrier
        .features
        .set(AssistantFeatures {
            cycle_start: true,
            ..AssistantFeatures::default()
        })
        .map_err(|_| denied())?;
    ack.features = vec![ASSISTANT_CYCLE_START_FEATURE.to_owned()];
    Ok(ack)
}

#[derive(Default, PartialEq)]
enum Step {
    #[default]
    Preview,
    Preparing,
    Confirm,
    Closed,
}

/// Only the reader holds the single-use proof and verifies the exact echo.
/// Keep the visit closed on invalid input, including a failed decode that
/// never reaches that reader. Concurrent calls cannot reopen a closed visit.
#[derive(Default)]
pub(super) struct Visit(Mutex<Step>);

impl Visit {
    fn advance(&self, expected: Step, next: Step) -> bool {
        let Ok(mut step) = self.0.lock() else {
            return false;
        };
        if *step != expected {
            *step = Step::Closed;
            return false;
        }
        *step = next;
        true
    }

    pub(super) async fn dispatch(
        &self,
        reader: &dyn AssistantPresentationPort,
        id: String,
        method: &str,
        params: Value,
    ) -> Dispatched {
        let invalid = |id| {
            Dispatched::Response(error_response(
                id,
                error_codes::INVALID_PARAMS,
                "invalid Assistant cycle request",
            ))
        };
        if method == METHOD_ASSISTANT_CYCLE_PREVIEW {
            if !self.advance(Step::Preview, Step::Preparing) || !reader.cycle_start_available() {
                return Dispatched::Response(unavailable(id));
            }
            let Ok(source) = serde_json::from_value::<AssistantOwnerWorkReference>(params) else {
                return invalid(id);
            };
            if source.encode_document().is_err() {
                return invalid(id);
            }
            let reply = reader.cycle_preview(source.clone()).await;
            let response = private_reply(id, reply, |preview| {
                preview.offer.validate_for(&source).is_ok()
            });
            if let Dispatched::GuardedResponse { response, guard } = response {
                if !reader.cycle_start_available() || !self.advance(Step::Preparing, Step::Confirm)
                {
                    return Dispatched::Response(unavailable(response.id));
                }
                return Dispatched::GuardedResponse { response, guard };
            }
            return response;
        }
        if method != METHOD_ASSISTANT_CYCLE_START
            || !self.advance(Step::Confirm, Step::Closed)
            || !reader.cycle_start_available()
        {
            return Dispatched::Response(unavailable(id));
        }
        let Ok(preview) = serde_json::from_value::<AssistantCyclePreview>(params) else {
            return invalid(id);
        };
        if preview.validate().is_err() || preview.offer.source.encode_document().is_err() {
            return invalid(id);
        }
        let reply = reader.cycle_start(preview.clone()).await;
        private_reply(id, reply, |value| value.validate_for(&preview).is_ok())
    }
}

fn private_reply<T: Serialize>(
    id: String,
    reply: Result<PrivateResponse<T>, PortError>,
    valid: impl FnOnce(&T) -> bool,
) -> Dispatched {
    // The port's detail can contain local or private data. Preserve the
    // stable error code without reflecting that detail to the peer.
    let PrivateResponse { value, guard } = match reply {
        Ok(reply) if valid(&reply.value) => reply,
        Ok(_) => return Dispatched::Response(port_error(id, &PortError::NotFound)),
        Err(error) => {
            return Dispatched::Response(error_response(
                id,
                error.code(),
                "Assistant cycle unavailable",
            ));
        }
    };
    let response = encode(id, Ok(value));
    if response.error.is_none()
        && crate::codec::encode_response(&response)
            .is_ok_and(|message| message.len() <= MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES)
    {
        Dispatched::GuardedResponse { response, guard }
    } else {
        Dispatched::Response(error_response(
            response.id,
            error_codes::INTERNAL,
            "invalid Assistant cycle reply",
        ))
    }
}
