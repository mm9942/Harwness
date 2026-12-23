//! Commands over the sealed Files route of the same pinned source.

use std::sync::{Arc, Weak};

use harw_sealed_files::client::HostError;
use harwness_sdk::{OperatorCommandClient, OperatorCommandConnection, OperatorCommandReceipt};

use super::{MobileCommandError, Result};
use crate::ServerProfile;
use crate::core::cloud_files::{CloudBrowseError, MobileTransfers};

/// Opens a Files visit of its own for each command operation.
pub(super) struct CommandFiles {
    /// Never held: a second opening of the transfer store fails while it is in use.
    pub(super) transfers: Weak<MobileTransfers>,
    pub(super) anchor: ServerProfile,
    pub(super) target: ServerProfile,
}

impl CommandFiles {
    pub(super) fn new(
        transfers: &Arc<MobileTransfers>,
        anchor: &ServerProfile,
        target: &ServerProfile,
    ) -> Self {
        Self {
            transfers: Arc::downgrade(transfers),
            anchor: anchor.clone(),
            target: target.clone(),
        }
    }

    /// `None`: there is no sealed route, because the store is closed or the source clearly
    /// does not offer commands on it. An error says nothing about that.
    pub(super) async fn connect(
        &self,
        client: &OperatorCommandClient,
        receipt: Option<&OperatorCommandReceipt>,
    ) -> Result<Option<OperatorCommandConnection>> {
        let Some(transfers) = self.transfers.upgrade() else {
            return Ok(None);
        };
        let source = transfers
            .cloud_file_source(self.anchor.clone(), self.target.clone())
            .map_err(|error| match error {
                CloudBrowseError::IdentityChanged => MobileCommandError::ForeignSource,
                _ => MobileCommandError::Unavailable,
            })?;
        drop(transfers);
        let host = source
            .host_call(HostError::Offline, |host| async move { Ok(host) })
            .await
            .map_err(|error| match error {
                HostError::IdentityChanged => MobileCommandError::ForeignSource,
                _ => MobileCommandError::Unavailable,
            })?;
        // The visit ends with its source, so the connection keeps the source itself.
        let visit = Box::new(source);
        let connection = match receipt {
            Some(receipt) => client
                .sealed_for_receipt(host, visit, receipt)
                .await
                .map(Some),
            None => client.sealed_offer(host, visit).await,
        };
        connection.map_err(MobileCommandError::from)
    }
}
