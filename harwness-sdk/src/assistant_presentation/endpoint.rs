//! Independent, manually operated diagnostics using the same authenticated
//! Client plane. This visit has no assistant/session mutation capabilities.

use std::{sync::Arc, time::Duration};

use harw_protocol::endpoint::{EndpointRequest, EndpointResponse};
use harw_session_remote::{ConnectCancellation, EndpointConnection};

use super::AssistantPresentationClient;
use crate::{
    DiagnosticOperation, DiagnosticResult, DiagnosticViewer, EndpointDescriptor,
    RemoteCallErrorKind, RemoteConnectError, SdkError,
};

/// An authenticated, non-reconnecting observation visit to one pinned gateway.
/// Invites and subscriptions are tied to the visit. Close it on logout.
pub struct EndpointVisit {
    channel: EndpointConnection,
    cancellation: ConnectCancellation,
    viewer: std::sync::OnceLock<DiagnosticViewer>,
}

impl AssistantPresentationClient {
    /// Open an independent diagnostic visit. No UIA selection, attachment or
    /// model is required. Only the target's explicit grants permit observation.
    ///
    /// # Errors
    /// Reports an unsupported endpoint, expired pin or connection failure.
    pub async fn open_endpoint_diagnostics(&self) -> crate::Result<EndpointVisit> {
        let cancellation = ConnectCancellation::new();
        let stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(Arc::clone(owner).connect_endpoint(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_endpoint(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        Ok(EndpointVisit {
            channel,
            cancellation: stop.disarm(),
            viewer: Default::default(),
        })
    }
}

impl EndpointVisit {
    async fn exchange(&self, request: EndpointRequest) -> crate::Result<EndpointResponse> {
        self.channel
            .exchange(request, &self.cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))
    }

    /// The authenticated viewer, once a directory has been received.
    #[must_use]
    pub fn viewer(&self) -> Option<&DiagnosticViewer> {
        self.viewer.get()
    }

    /// Discover only live, explicitly granted endpoints.
    ///
    /// # Errors
    /// Refuses a changed viewer or a malformed directory.
    pub async fn directory(&self) -> crate::Result<Vec<EndpointDescriptor>> {
        let EndpointResponse::Directory { viewer, endpoints } =
            self.exchange(EndpointRequest::Discover).await?
        else {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol));
        };
        if self.viewer.get_or_init(|| viewer.clone()) != &viewer {
            self.close();
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityRevoked));
        }
        Ok(endpoints)
    }

    /// Ask an enrolled endpoint on the same account to review this viewer.
    /// This does not grant observation. Keep the visit open during review.
    ///
    /// # Errors
    /// Refuses invalid, duplicate, unavailable or unauthorized invitations.
    pub async fn invite(&self, code: u64) -> crate::Result<()> {
        if !harw_protocol::endpoint::valid_code(code) {
            return Err(SdkError::invalid("code", "invalid diagnostic invitation"));
        }
        match self.exchange(EndpointRequest::Invite { code }).await? {
            EndpointResponse::Invited => Ok(()),
            _ => Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
        }
    }

    /// Perform one reviewed operation with the exact discovered reference.
    /// Never retries effects. Resolve a lost capture acknowledgement using
    /// CaptureStatus with the same id, on the same authorized target.
    ///
    /// # Errors
    /// Refuses ungranted capture, invalid durations and changed authority.
    pub async fn query(
        &self,
        endpoint: &EndpointDescriptor,
        operation: DiagnosticOperation,
    ) -> crate::Result<DiagnosticResult> {
        if self.viewer.get().is_none() || !endpoint.allows(&operation) {
            return Err(SdkError::invalid(
                "endpoint",
                "invalid diagnostic operation",
            ));
        }
        let request = EndpointRequest::Query {
            target: endpoint.target.clone(),
            operation,
        };
        match self.exchange(request).await? {
            EndpointResponse::Result { target, result } if target == endpoint.target => Ok(result),
            _ => Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
        }
    }

    /// Cancel all outstanding operations on this diagnostic visit only.
    pub fn close(&self) {
        self.cancellation.cancel();
        self.channel.close();
    }
}

impl Drop for EndpointVisit {
    fn drop(&mut self) {
        self.close();
    }
}
