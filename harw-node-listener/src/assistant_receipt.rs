//! Read an explicit Assistant turn's durable status on a new authorized carrier.

use std::sync::Arc;

use harw_protocol::{
    PortError,
    uia::{AssistantSubmitStatus, AssistantSubmitStatusReply, AssistantSubmitStatusRequest},
};
use harw_session_host::{AssistantSubmitStatus as HostSubmitStatus, HostConnection};
use harw_session_ws::response_guard::{PrivateResponse, PrivateResponseGuard};
use harw_types::ItemId;

pub(super) async fn read(
    connection: &Arc<HostConnection>,
    request: AssistantSubmitStatusRequest,
) -> Result<PrivateResponse<AssistantSubmitStatusReply>, PortError> {
    let request_id = ItemId::try_from_str(request.request_id.as_str())
        .map_err(|_| PortError::Protocol("invalid Assistant request identifier".into()))?;
    let (observed, held) = connection
        .read_persistent_uia_submit_status_guarded(
            &request.instance,
            request.config_revision,
            &request_id,
            request.historical.map(|witness| witness.text_digest),
        )
        .await
        .map_err(super::assistant::read_error)?;
    let status = match observed {
        HostSubmitStatus::Unknown => AssistantSubmitStatus::Unknown,
        HostSubmitStatus::UserCommitted { user_message } => {
            AssistantSubmitStatus::UserCommitted { user_message }
        }
        HostSubmitStatus::Completed {
            user_message,
            assistant_message,
        } => AssistantSubmitStatus::Completed {
            user_message,
            assistant_message,
        },
    };
    Ok(PrivateResponse {
        value: AssistantSubmitStatusReply {
            instance: request.instance,
            config_revision: request.config_revision,
            request_id: request.request_id,
            status,
        },
        guard: PrivateResponseGuard::new_polling(move |transmit| held.try_release(transmit)),
    })
}
