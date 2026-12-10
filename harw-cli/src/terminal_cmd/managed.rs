//! Selects the enrolled managed terminal carrier or an unmanaged pinned alias.

use std::path::PathBuf;

use harw_session_remote::ConnectionProfile;
use harw_session_remote::terminal::{TerminalConnection, TerminalProfileInfo, TerminalSnapshot};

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

    pub(super) async fn lookup_saved(
        &self,
        identity: &ReceiptIdentity,
        receipt: &Record,
    ) -> Result<Option<TerminalSnapshot>, String> {
        match self {
            Self::Pinned(target) => target.lookup_saved(identity, receipt).await,
            Self::Managed(target) => {
                let origin = managed_origin(identity, &receipt.binding.endpoint)?;
                let profile = TerminalProfileInfo {
                    id: receipt.profile.clone(),
                    account: receipt.account.clone(),
                };
                target
                    .lookup_terminal_open(origin, &receipt.request_id, &profile)
                    .await
                    .map_err(|error| format!("{}: {error}", target.profile().label()))
            }
        }
    }
}

fn managed_origin(identity: &ReceiptIdentity, endpoint: &str) -> Result<[u8; 32], String> {
    let enrollment = identity
        .managed_enrollment
        .as_deref()
        .ok_or("Missing managed Terminal enrollment")?;
    let prefix = format!("managed:{enrollment}:");
    let origin = endpoint
        .strip_prefix(&prefix)
        .and_then(|value| {
            let hash = blake3::Hash::from_hex(value).ok()?;
            (hash.to_hex().as_str() == value).then_some(*hash.as_bytes())
        })
        .ok_or("The saved terminal Open is bound to another managed route")?;
    Ok(origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_open_receipt_requires_same_enrollment_and_canonical_origin() {
        let identity = ReceiptIdentity {
            home: PathBuf::from("unused"),
            caller: Caller {
                profile: "default".into(),
                node: "device".into(),
                pin: "pin".into(),
            },
            managed_enrollment: Some("exact-enrollment".into()),
        };
        let bytes = [0xab; 32];
        let digest = blake3::Hash::from_bytes(bytes).to_hex();
        assert_eq!(
            managed_origin(&identity, &format!("managed:exact-enrollment:{digest}")),
            Ok(bytes)
        );
        assert!(managed_origin(&identity, &format!("managed:other-enrollment:{digest}")).is_err());
        let upper = digest.as_str().to_ascii_uppercase();
        assert!(managed_origin(&identity, &format!("managed:exact-enrollment:{upper}")).is_err());
        assert!(managed_origin(&identity, digest.as_str()).is_err());
    }
}
