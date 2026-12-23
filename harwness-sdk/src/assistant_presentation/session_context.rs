//! An independently approved read with the same enrolled signer and pin.
//! No transcript attachment, selection, background visit or UIA capability.
use std::time::Duration;

use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{RemoteCallErrorKind, RemoteConnectError, SdkError};

impl AssistantPresentationClient {
    /// Read only the live context measurements of one issuer-granted creator
    /// session. The caller must enforce the shorter local display lifetime.
    ///
    /// # Errors
    /// Refuses older peers, expired grants, a different owner or wrong target.
    pub async fn session_context(
        &self,
        id: &str,
    ) -> crate::Result<harw_protocol::endpoint::context::Reply> {
        if !harw_protocol::endpoint::context::valid_session(id) {
            return Err(SdkError::invalid("session", "invalid context selector"));
        }
        let session = harw_types::SessionId::try_from_str(id)
            .map_err(|_| SdkError::invalid("session", "invalid context selector"))?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_session_context(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(connector.connect_session_context(&self.profile.0, &cancellation))
                    .await
                    .map_err(RemoteConnectError::from_remote)?
            }
        };
        let reply = channel
            .read(session, &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))?;
        let local = self.context.rollover_identity();
        if reply.viewer.node != local.node_id
            || Some(reply.viewer.key_fingerprint)
                != harw_node_transport::node_key_fingerprint(&local.public_key)
        {
            return Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied));
        }
        Ok(reply)
    }
}
