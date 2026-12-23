//! Projects with their own memory: six strictly decoded owner requests.
//!
//! The host decides on every call whether the connection negotiated the
//! feature. A rejected request is never echoed: it can carry a project name.

use harw_protocol::methods::{
    METHOD_PROJECT_CREATE, METHOD_PROJECT_MEMORY_DELETE, METHOD_PROJECT_MEMORY_GET,
    METHOD_PROJECT_MEMORY_RELINK, METHOD_PROJECT_MEMORY_SOURCES, METHOD_PROJECT_MEMORY_UPDATE,
};
use harw_protocol::project_memory::{
    ProjectCreateParams, ProjectMemoryDeleteParams, ProjectMemoryRelinkParams, ProjectMemoryTarget,
    ProjectMemoryUpdateParams,
};

use super::*;

pub(super) async fn dispatch(
    port: &dyn SessionPort,
    method: &str,
    id: String,
    params: Value,
) -> ResponseEnvelope {
    match method {
        METHOD_PROJECT_CREATE => match checked(&id, params, ProjectCreateParams::validate) {
            Ok(params) => encode(id, port.project_create(params).await),
            Err(response) => *response,
        },
        METHOD_PROJECT_MEMORY_GET => match checked(&id, params, ProjectMemoryTarget::validate) {
            Ok(params) => encode(id, port.project_memory(params).await),
            Err(response) => *response,
        },
        METHOD_PROJECT_MEMORY_SOURCES => {
            match checked(&id, params, ProjectMemoryTarget::validate) {
                Ok(params) => encode(id, port.project_memory_sources(params).await),
                Err(response) => *response,
            }
        }
        METHOD_PROJECT_MEMORY_UPDATE => {
            match checked(&id, params, ProjectMemoryUpdateParams::validate) {
                Ok(params) => encode(id, port.project_memory_update(params).await),
                Err(response) => *response,
            }
        }
        METHOD_PROJECT_MEMORY_RELINK => {
            match checked(&id, params, ProjectMemoryRelinkParams::validate) {
                Ok(params) => encode(id, port.project_memory_relink(params).await),
                Err(response) => *response,
            }
        }
        METHOD_PROJECT_MEMORY_DELETE => {
            match checked(&id, params, ProjectMemoryDeleteParams::validate) {
                Ok(params) => encode(id, port.project_memory_delete(params).await),
                Err(response) => *response,
            }
        }
        _ => error_response(
            id,
            error_codes::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        ),
    }
}

/// Decodes and validates one request; a failure is the finished response.
fn checked<P: DeserializeOwned>(
    id: &str,
    params: Value,
    validate: fn(&P) -> Result<(), PortError>,
) -> Result<P, Box<ResponseEnvelope>> {
    serde_json::from_value::<P>(params)
        .ok()
        .filter(|params| validate(params).is_ok())
        .ok_or_else(|| {
            Box::new(error_response(
                id.to_owned(),
                error_codes::INVALID_PARAMS,
                "invalid project memory request",
            ))
        })
}
