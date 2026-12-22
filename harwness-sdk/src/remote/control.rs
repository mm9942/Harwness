//! Changes to existing sessions: rename, project move and the mode, model and
//! effort settings. Each call is one request on the already connected session
//! port; the host decides on every call. There is no retry and no local
//! fallback.

use harw_protocol::session_wire::{
    HelloAck, PROJECTS_WIRE_MINOR, RenameParams, SetEffortParams, SetModeParams, SetModelParams,
    SetProjectParams, features,
};
use harw_session_client::hosted_state_word;

use super::views::ProjectMemoryStateV1;
use super::{RemoteHarwness, RemoteSession, renewal, session_error};
use crate::remote_error::call_error;
use crate::{
    Mode, ReasoningEffort, RemoteCallErrorKind, RemoteSessionRef, Result, SdkError, SessionRowV1,
};

/// Longest project key accepted by the host.
const MAX_WORKSPACE_KEY_BYTES: usize = 128;
/// Longest model name sent to the host.
const MAX_MODEL_BYTES: usize = 256;

#[derive(Clone, Copy)]
pub(super) struct ManageGrants {
    rename: bool,
    assign: bool,
}

impl ManageGrants {
    pub(super) fn negotiated(requested: bool, ack: &HelloAck) -> Self {
        let granted = |feature: &str| {
            requested
                && ack.granted.observe
                && ack.granted.steer
                && ack.wire_minor >= PROJECTS_WIRE_MINOR
                && ack.features.iter().any(|name| name == feature)
        };
        Self {
            rename: granted(features::PROJECTS),
            assign: granted(features::EXISTING_PROJECT_ASSIGNMENT_V1),
        }
    }
}

fn denied() -> SdkError {
    SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied)
}

impl RemoteHarwness {
    /// Source check first, then the negotiated grant; both before any request.
    fn require_management(&self, session: &RemoteSessionRef, granted: bool) -> Result<()> {
        if self.source() != session.source() {
            return Err(SdkError::ForeignSessionSource);
        }
        if !granted {
            return Err(denied());
        }
        Ok(())
    }

    /// Set the display title of an existing session. The title is trimmed.
    /// The returned row is the host's view after the change.
    ///
    /// # Errors
    /// [`SdkError::ForeignSessionSource`] for another client's reference,
    /// authority denied without
    /// [`crate::RemoteBuilder::with_session_management`] and the host's grant,
    /// and [`SdkError::InvalidInput`] for an empty title or control
    /// characters. These are checked before any request. Host and connection
    /// failures are [`SdkError::Session`] on a local socket and
    /// [`SdkError::RemoteCall`] on a node connection. Nothing is retried: after
    /// a transport failure the outcome is unknown.
    pub async fn rename_session_v1(
        &self,
        session: &RemoteSessionRef,
        title: &str,
    ) -> Result<SessionRowV1> {
        self.require_management(session, self.manage.rename)?;
        let title = title.trim();
        if title.is_empty() || title.chars().any(char::is_control) {
            return Err(SdkError::invalid(
                "title",
                "must be non-empty and free of control characters",
            ));
        }
        let session_id = session.id().to_core()?;
        let row = self
            .port()
            .rename(RenameParams {
                session_id: session_id.clone(),
                title: title.to_owned(),
            })
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        if row.session_id != session_id {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol));
        }
        Ok(SessionRowV1 {
            session: self.session_ref(&row.session_id),
            workspace_key: row.project_key,
            title: row.title,
            state: hosted_state_word(&row.state).to_owned(),
            updated_at: row.updated_at.to_string(),
            turns: row.turns,
            memory: row
                .memory
                .map(|memory| ProjectMemoryStateV1::from_wire(memory.state)),
        })
    }

    /// Assign a session to another project. Only an existing project of the
    /// host can be selected; the key is opaque and never a path.
    ///
    /// # Errors
    /// [`SdkError::ForeignSessionSource`] for another client's reference,
    /// authority denied without
    /// [`crate::RemoteBuilder::with_session_management`] and the host's
    /// assignment grant, and [`SdkError::InvalidInput`] for an empty key or
    /// one above 128 bytes. These are checked before any request. Host and
    /// connection failures are [`SdkError::Session`] on a local socket and
    /// [`SdkError::RemoteCall`] on a node connection. Nothing is retried: after
    /// a transport failure the outcome is unknown.
    pub async fn move_session_v1(
        &self,
        session: &RemoteSessionRef,
        workspace_key: &str,
    ) -> Result<()> {
        self.require_management(session, self.manage.assign)?;
        if workspace_key.trim().is_empty() || workspace_key.len() > MAX_WORKSPACE_KEY_BYTES {
            return Err(SdkError::invalid(
                "workspace_key",
                "must be non-empty and at most 128 bytes",
            ));
        }
        self.port()
            .set_existing_project(SetProjectParams {
                session_id: session.id().to_core()?,
                project_key: workspace_key.to_owned(),
            })
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))
    }
}

// The setters return futures that own their request instead of borrowing the
// session: its frame source is not `Sync`, so a borrow would not be `Send`.
impl RemoteSession {
    /// A live attachment with the `control` capability, checked before any
    /// request.
    fn require_control(&self) -> Result<()> {
        if let Some(kind) = self.stream_end {
            return Err(SdkError::RemoteCall(kind));
        }
        if !self.may_control {
            return Err(denied());
        }
        Ok(())
    }

    /// Change the interaction mode of this session. The host applies it at the
    /// next turn boundary: `Ok` means accepted, not that a running turn
    /// changed. A mode never raises the host's own permission ceiling.
    ///
    /// # Errors
    /// Authority denied without the `control` capability, and the recorded
    /// reason once the stream has ended; both without a request. Host and
    /// connection failures are [`SdkError::Session`] on a local socket and
    /// [`SdkError::RemoteCall`] on a node connection. Nothing is retried: after
    /// a transport failure the outcome is unknown.
    pub fn set_mode(&self, mode: Mode) -> impl Future<Output = Result<()>> + Send + use<> {
        let params = self.require_control().map(|()| SetModeParams {
            session_id: self.wire_id.clone(),
            mode: mode.to_core().as_str().to_owned(),
        });
        let port = renewal::current(&self.link);
        let origin = self.origin.clone();
        async move {
            port.set_mode(params?)
                .await
                .map_err(|error| call_error(&origin, error, session_error))
        }
    }

    /// Change the model of this session. The name is trimmed. The host applies
    /// it at the next turn boundary: `Ok` means accepted, not that a running
    /// turn changed.
    ///
    /// # Errors
    /// Authority denied without the `control` capability, the recorded reason
    /// once the stream has ended, and [`SdkError::InvalidInput`] for an empty
    /// name, one above 256 bytes or control characters; all without a request.
    /// Host and connection failures are [`SdkError::Session`] on a local socket
    /// and [`SdkError::RemoteCall`] on a node connection. Nothing is retried:
    /// after a transport failure the outcome is unknown.
    pub fn set_model(&self, model: &str) -> impl Future<Output = Result<()>> + Send + use<> {
        let params = self.model_params(model);
        let port = renewal::current(&self.link);
        let origin = self.origin.clone();
        async move {
            port.set_model(params?)
                .await
                .map_err(|error| call_error(&origin, error, session_error))
        }
    }

    fn model_params(&self, model: &str) -> Result<SetModelParams> {
        self.require_control()?;
        let model = model.trim();
        if model.is_empty() || model.len() > MAX_MODEL_BYTES || model.chars().any(char::is_control)
        {
            return Err(SdkError::invalid(
                "model",
                "must be non-empty, at most 256 bytes and free of control characters",
            ));
        }
        Ok(SetModelParams {
            session_id: self.wire_id.clone(),
            model: model.to_owned(),
        })
    }

    /// Change the reasoning effort of this session. The host applies it at the
    /// next turn boundary: `Ok` means accepted, not that a running turn
    /// changed.
    ///
    /// # Errors
    /// Authority denied without the `control` capability, and the recorded
    /// reason once the stream has ended; both without a request. Host and
    /// connection failures are [`SdkError::Session`] on a local socket and
    /// [`SdkError::RemoteCall`] on a node connection. Nothing is retried: after
    /// a transport failure the outcome is unknown.
    pub fn set_effort(
        &self,
        effort: ReasoningEffort,
    ) -> impl Future<Output = Result<()>> + Send + use<> {
        let params = self.require_control().map(|()| SetEffortParams {
            session_id: self.wire_id.clone(),
            effort: effort.to_core().to_string(),
        });
        let port = renewal::current(&self.link);
        let origin = self.origin.clone();
        async move {
            port.set_effort(params?)
                .await
                .map_err(|error| call_error(&origin, error, session_error))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::session_wire::ClientCaps;

    #[test]
    fn management_needs_opt_in_version_caps_and_the_exact_feature() {
        let mut ack = HelloAck {
            wire_minor: PROJECTS_WIRE_MINOR,
            features: vec![
                features::PROJECTS.into(),
                features::EXISTING_PROJECT_ASSIGNMENT_V1.into(),
            ],
            host_epoch: 2,
            granted: ClientCaps::ALL,
        };
        let none = |requested, ack: &HelloAck| {
            let grants = ManageGrants::negotiated(requested, ack);
            !grants.rename && !grants.assign
        };
        assert!(none(false, &ack));
        let grants = ManageGrants::negotiated(true, &ack);
        assert!(grants.rename && grants.assign);
        ack.granted.steer = false;
        assert!(none(true, &ack));
        ack.granted.steer = true;
        ack.granted.observe = false;
        assert!(none(true, &ack));
        ack.granted.observe = true;
        ack.wire_minor = PROJECTS_WIRE_MINOR - 1;
        assert!(none(true, &ack));
        ack.wire_minor = PROJECTS_WIRE_MINOR;
        ack.features = vec![features::PROJECTS.into()];
        let grants = ManageGrants::negotiated(true, &ack);
        assert!(grants.rename && !grants.assign);
    }
}
