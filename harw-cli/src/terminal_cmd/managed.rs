//! Selects the enrolled managed terminal carrier or an unmanaged pinned alias.

use std::path::PathBuf;

use harw_session_remote::{ConnectionProfile, terminal::TerminalConnection};

use crate::attach_cmd::{ManagedTarget, Target, managed_terminal_target};

use super::entry::ReceiptIdentity;
use super::open_receipts::{Caller, Record};
use super::pinned;

pub(super) enum TerminalTarget {
    Pinned(pinned::TerminalTarget),
    Managed(ManagedTarget),
}

impl TerminalTarget {
    pub(super) async fn new(target: Target, home: PathBuf) -> Result<Self, String> {
        if let Some(target) = managed_terminal_target(&target, home.clone()).await? {
            return Ok(Self::Managed(target));
        }
        Ok(Self::Pinned(pinned::TerminalTarget::new(target, home).await?))
    }

    pub(super) fn profile(&self) -> &ConnectionProfile {
        match self {
            Self::Pinned(target) => target.profile(),
            Self::Managed(target) => target.profile(),
        }
    }

    pub(super) async fn connect(&self) -> Result<TerminalConnection, String> {
        match self {
            Self::Pinned(target) => target.connect().await,
            Self::Managed(target) => target.connect_terminal().await
                .map_err(|error| format!("{}: {error}", target.profile().label())),
        }
    }

    pub(super) async fn receipt_identity(&self) -> Result<ReceiptIdentity, String> {
        match self {
            Self::Pinned(target) => target.receipt_identity().await,
            Self::Managed(target) => {
                let (home, profile, node, pin, enrollment) = target.terminal_receipt_identity().await?;
                Ok(ReceiptIdentity { home, caller: Caller { profile, node, pin }, managed_enrollment: Some(enrollment) })
            }
        }
    }

    pub(super) fn route_binding(&self, identity: &ReceiptIdentity, connection: &TerminalConnection) -> Result<String, String> {
        match self {
            Self::Pinned(target) => target.route_binding(identity, connection),
            Self::Managed(target) => {
                if connection.route_retired() || connection.authenticated_node() != target.profile().node_id() {
                    return Err("The authenticated terminal route retired or changed identity".into());
                }
                let enrollment = identity.managed_enrollment.as_deref().ok_or("Missing managed Terminal enrollment")?;
                let record = connection.managed_route_record().ok_or("Missing signed terminal locator record")?;
                Ok(format!("managed:{enrollment}:{}", blake3::Hash::from_bytes(record).to_hex()))
            }
        }
    }

    pub(super) async fn connect_saved(&self, identity: &ReceiptIdentity, receipt: &Record) -> Result<TerminalConnection, String> {
        match self {
            Self::Pinned(target) => target.connect_saved(identity, receipt).await,
            Self::Managed(target) => {
                let enrollment = identity.managed_enrollment.as_deref().ok_or("Missing managed Terminal enrollment")?;
                let prefix = format!("managed:{enrollment}:");
                let record = receipt.binding.endpoint.strip_prefix(&prefix)
                    .and_then(|value| blake3::Hash::from_hex(value).ok())
                    .ok_or("The saved terminal Open is bound to another managed route")?;
                target.connect_terminal_at(Some(*record.as_bytes())).await
                    .map_err(|error| format!("{}: {error}", target.profile().label()))
            }
        }
    }
}
