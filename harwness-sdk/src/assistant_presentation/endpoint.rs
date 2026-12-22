//! Independent, manually operated diagnostics using the same authenticated
//! Client plane. This visit has no assistant/session mutation capabilities.

use std::{sync::Arc, time::Duration};

use harw_protocol::endpoint::{
    EndpointDescriptorV2, EndpointRequest, EndpointResponse, StandingRow,
};
use harw_session_remote::{ConnectCancellation, EndpointConnection};

use super::AssistantPresentationClient;
use crate::{
    DiagnosticOperation, DiagnosticResult, DiagnosticViewer, EndpointDescriptor, EndpointRef,
    RemoteCallErrorKind, RemoteConnectError, SdkError,
};

/// An authenticated, non-reconnecting observation visit to one pinned gateway.
/// Invites and subscriptions are tied to the visit. Close it on logout.
pub struct EndpointVisit {
    channel: EndpointConnection,
    cancellation: ConnectCancellation,
    viewer: std::sync::OnceLock<DiagnosticViewer>,
}

/// One directory read with everything the host reports about its rows.
#[derive(Clone, Debug)]
pub struct EndpointListing {
    /// The endpoint and its verified details. `None` means that an older host
    /// does not report them. It does not mean that the endpoint is offline.
    pub rows: Vec<(EndpointDescriptor, Option<EndpointDescriptorV2>)>,
    /// The host has more rows than it could send.
    pub truncated: bool,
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
        self.recognize(&viewer)?;
        Ok(endpoints)
    }

    /// The standing grants this viewer holds.
    ///
    /// # Errors
    /// An older host answers `NotFound`. A changed viewer is refused.
    pub async fn standing_grants(&self) -> crate::Result<Vec<StandingRow>> {
        let EndpointResponse::StandingGrants { viewer, grants, .. } =
            self.exchange(EndpointRequest::StandingGrants).await?
        else {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol));
        };
        self.recognize(&viewer)?;
        Ok(grants)
    }

    /// Give up a standing grant. `false` means access has ended, but the phone
    /// has not stored it yet. Never repeated here.
    ///
    /// # Errors
    /// Refuses an unknown grant or a malformed answer.
    pub async fn withdraw_standing(&self, id: u64) -> crate::Result<bool> {
        match self
            .exchange(EndpointRequest::WithdrawStanding { id })
            .await?
        {
            EndpointResponse::StandingWithdrawn {
                id: ended,
                confirmed,
            } if ended == id => Ok(confirmed),
            _ => Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol)),
        }
    }

    /// One visit belongs to one exact viewer.
    fn recognize(&self, viewer: &DiagnosticViewer) -> crate::Result<()> {
        if self.viewer.get_or_init(|| viewer.clone()) == viewer {
            return Ok(());
        }
        self.close();
        Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityRevoked))
    }

    /// Discover granted endpoints with verified identities and their last
    /// observed presence. Rows which are not reachable are a status only and
    /// accept no operation. An older host reports no details.
    ///
    /// # Errors
    /// Refuses a changed viewer or a malformed directory.
    pub async fn listing(&self) -> crate::Result<EndpointListing> {
        if !self.channel.supports_v2() {
            let endpoints = self.directory().await?;
            return Ok(EndpointListing {
                rows: endpoints.into_iter().map(|row| (row, None)).collect(),
                truncated: false,
            });
        }
        let EndpointResponse::DirectoryV2 {
            viewer,
            endpoints,
            truncated,
        } = self.exchange(EndpointRequest::DiscoverV2).await?
        else {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol));
        };
        self.recognize(&viewer)?;
        Ok(EndpointListing {
            rows: endpoints
                .into_iter()
                .map(|row| (row.to_v1(), Some(row)))
                .collect(),
            truncated,
        })
    }

    /// Read the exact rights which this viewer holds on a reachable endpoint.
    /// The host answers from its verified evidence.
    ///
    /// # Errors
    /// Refuses rows without rights and a changed authority.
    pub async fn capabilities(
        &self,
        endpoint: &EndpointDescriptorV2,
    ) -> crate::Result<DiagnosticResult> {
        self.query_v2(endpoint, DiagnosticOperation::Capabilities)
            .await
    }

    /// Perform one reviewed operation on a row with verified details. A
    /// capture with a purpose and limits needs such a row.
    /// Never retries effects. Resolve a lost capture acknowledgement using
    /// CaptureStatus with the same id, on the same authorized target.
    ///
    /// # Errors
    /// Refuses ungranted operations, invalid limits and changed authority.
    pub async fn query_v2(
        &self,
        endpoint: &EndpointDescriptorV2,
        operation: DiagnosticOperation,
    ) -> crate::Result<DiagnosticResult> {
        if self.viewer.get().is_none() || !endpoint.allows(&operation) {
            return Err(SdkError::invalid(
                "endpoint",
                "invalid diagnostic operation",
            ));
        }
        self.ask(&endpoint.target, operation).await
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
        self.ask(&endpoint.target, operation).await
    }

    async fn ask(
        &self,
        exact: &EndpointRef,
        operation: DiagnosticOperation,
    ) -> crate::Result<DiagnosticResult> {
        let request = EndpointRequest::Query {
            target: exact.clone(),
            operation,
        };
        match self.exchange(request).await? {
            EndpointResponse::Result { target, result } if &target == exact => Ok(result),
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
