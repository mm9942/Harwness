//! Negotiation and one-shot binding state live on the session socket.
//! A replaced attachment cannot use a previous bind, even at the same head.
//! The port independently rechecks the owner and grant during dispatch and delivery.

use std::{collections::HashMap, sync::Arc};

use harw_protocol::{
    PortError, RequestEnvelope, SessionPort,
    methods::METHOD_PLAN_STATUS,
    plan_status::{PLAN_STATUS_WIRE_MINOR, PlanStatusReply, PlanStatusRequest},
    session_wire::{HelloParams, error_codes, features::PLAN_STATUS_V1},
};
use harw_types::SessionId;

use super::{Attachment, Dispatched, Finished, PrivateResponseGuard, domain};
use crate::codec::{error_response, ok_response};

pub(super) const MAX_MESSAGE_BYTES: usize = 4096;

pub(super) fn offered(request: &RequestEnvelope) -> bool {
    let Some(names) = request
        .params
        .get("features")
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };
    if !names
        .iter()
        .any(|name| name.as_str() == Some(PLAN_STATUS_V1))
    {
        return false;
    }
    serde_json::from_value::<HelloParams>(request.params.clone()).is_ok_and(|hello| {
        hello.wire_minor >= PLAN_STATUS_WIRE_MINOR
            && hello.requested_caps.is_none_or(|caps| caps.observe)
            && hello
                .features
                .iter()
                .filter(|name| name.as_str() == PLAN_STATUS_V1)
                .count()
                == 1
    })
}

pub(super) struct Pending {
    id: String,
    epoch: u64,
    request: PlanStatusRequest,
}

impl Pending {
    pub(super) fn consume(&self, attachments: &mut HashMap<SessionId, Attachment>) {
        if let Some(attachment) = attachments.get_mut(&self.request.session_id) {
            attachment.plan_binding = None;
        }
    }
}

pub(super) fn prepare(
    request: &RequestEnvelope,
    attachments: &HashMap<SessionId, Attachment>,
    enabled: bool,
) -> Result<Option<Pending>, ()> {
    if request.method != METHOD_PLAN_STATUS {
        return Ok(None);
    }
    if !enabled
        || !domain::valid_id(&request.id)
        || !domain::request_fits(request, MAX_MESSAGE_BYTES)
    {
        return Err(());
    }
    let query: PlanStatusRequest =
        serde_json::from_value(request.params.clone()).map_err(|_| ())?;
    query.validate().map_err(|_| ())?;
    let attachment = attachments.get(&query.session_id).ok_or(())?;
    if attachment.pump.is_finished() {
        return Err(());
    }
    if query.expected_binding.is_some() {
        let receipt = attachment.plan_binding.as_ref().ok_or(())?;
        let bind = PlanStatusRequest {
            expected_binding: None,
            ..query.clone()
        };
        if receipt.inspection(&bind).map_err(|_| ())? != query {
            return Err(());
        }
    }
    Ok(Some(Pending {
        id: request.id.clone(),
        epoch: attachment.epoch,
        request: query,
    }))
}

pub(super) fn finish(
    pending: &mut Option<Pending>,
    attachments: &mut HashMap<SessionId, Attachment>,
    finished: &Finished,
) -> bool {
    if pending
        .as_ref()
        .is_none_or(|read| read.id != finished.request_id)
    {
        return true;
    }
    let Some(read) = pending.take() else {
        return false;
    };
    let Dispatched::GuardedResponse { response, .. } = &finished.dispatched else {
        return matches!(&finished.dispatched, Dispatched::Response(response) if response.error.is_some());
    };
    let Some(attachment) = attachments.get_mut(&read.request.session_id) else {
        return false;
    };
    if attachment.epoch != read.epoch || attachment.pump.is_finished() {
        return false;
    }
    if read.request.expected_binding.is_none() {
        let Some(receipt) = response
            .result
            .clone()
            .and_then(|value| serde_json::from_value::<PlanStatusReply>(value).ok())
            .filter(|reply| reply.validate_for(&read.request).is_ok())
        else {
            return false;
        };
        attachment.plan_binding = Some(receipt);
    }
    true
}

pub(super) async fn execute(port: Arc<dyn SessionPort>, request: RequestEnvelope) -> Dispatched {
    let RequestEnvelope { id, params, .. } = request;
    let refuse =
        |code| Dispatched::Response(error_response(id.clone(), code, "plan status unavailable"));
    let Ok(query) = serde_json::from_value::<PlanStatusRequest>(params) else {
        return refuse(error_codes::INVALID_PARAMS);
    };
    if query.validate().is_err() {
        return refuse(error_codes::INVALID_PARAMS);
    }
    let reply = match port.plan_status(query.clone()).await {
        Ok(reply) if reply.validate_for(&query).is_ok() => reply,
        Ok(_) => return refuse(error_codes::DENIED),
        Err(error) => return refuse(error.code()),
    };
    let Ok(result) = serde_json::to_value(&reply) else {
        return refuse(error_codes::INTERNAL);
    };
    Dispatched::GuardedResponse {
        response: ok_response(id, result),
        guard: PrivateResponseGuard::new(move |write| {
            reply.validate_for(&query).map_err(|_| PortError::Revoked)?;
            port.while_plan_status_current(&query, &reply, write)
        }),
    }
}
