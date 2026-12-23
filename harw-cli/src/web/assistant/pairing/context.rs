//! A context login pins the complete issuer grant at code generation. Only
//! the intended session selector, opaque binding and deadline are retained.
use harw_protocol::endpoint::context::{Reply, valid_session};
use serde::{Deserialize, Serialize};

use super::{
    super::{Client, Failure, Result},
    time,
};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct ContextBinding {
    pub(in super::super) session: String,
    grant: String,
    issued: u64,
    expires: u64,
}

fn grant(row: &Reply) -> Result<String> {
    let identity = serde_json::to_vec(&(
        "web-session-context-v1",
        &row.viewer,
        &row.target,
        &row.session,
    ))
    .map_err(|_| Failure::Denied)?;
    Ok(blake3::hash(&identity).to_hex().to_string())
}

impl ContextBinding {
    pub(super) async fn pin(client: &Client, id: &str) -> Result<Self> {
        if !valid_session(id) {
            return Err(Failure::Invalid);
        }
        let issued = time().map_err(|_| Failure::Expired)?;
        let reply = client.session_context(id).await?;
        // Rounding down plus measuring from before the visit errs toward
        // earlier expiry, including setup time and the return trip.
        let expires = issued
            .checked_add(u64::from(reply.remaining_ms / 1000))
            .ok_or(Failure::Expired)?;
        let binding = Self {
            session: id.to_owned(),
            grant: grant(&reply)?,
            issued,
            expires,
        };
        binding.lifetime()?;
        Ok(binding)
    }

    pub(super) fn live(&self, now: u64) -> bool {
        now >= self.issued
            && now < self.expires
            && self.expires.saturating_sub(self.issued)
                <= u64::from(harw_protocol::endpoint::MAX_LEASE_SECS)
            && valid_session(&self.session)
    }

    pub(super) fn remaining(&self, now: u64) -> u64 {
        if self.live(now) {
            self.expires - now
        } else {
            0
        }
    }

    pub(in super::super) fn lifetime(&self) -> Result<u64> {
        let now = time().map_err(|_| Failure::Expired)?;
        self.live(now)
            .then(|| self.expires - now)
            .ok_or(Failure::Expired)
    }

    pub(in super::super) fn matches(&self, row: &Reply) -> bool {
        self.session == row.session.as_str()
            && grant(row).is_ok_and(|digest| digest == self.grant)
            && self.lifetime().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::endpoint::{DiagnosticViewer, EndpointRef};
    use harw_types::{DeviceId, NodeId, SessionId, TenantId};

    #[test]
    fn context_pairing_cannot_follow_a_grant_replacement_or_other_session()
    -> std::result::Result<(), ()> {
        let issued = time()?;
        let mut reply = Reply {
            target: EndpointRef {
                node: NodeId::new(),
                runtime_epoch: 2,
                grant_revision: 3,
                route_epoch: 4,
            },
            viewer: DiagnosticViewer {
                tenant: TenantId::new(),
                device: DeviceId::new(),
                node: NodeId::new(),
                key_fingerprint: [1; 32],
                membership_revision: 5,
            },
            session: SessionId::new(),
            remaining_ms: 60_000,
            observation: Default::default(),
        };
        let bound = ContextBinding {
            session: reply.session.as_str().to_owned(),
            grant: grant(&reply).map_err(|_| ())?,
            issued,
            expires: issued + 60,
        };
        assert!(!bound.live(issued - 1));
        assert!(!bound.live(issued + 60));
        reply.remaining_ms = 25_001;
        assert!(bound.matches(&reply));
        let original = reply.clone();
        reply.target.grant_revision += 1;
        assert!(!bound.matches(&reply));
        reply = original.clone();
        reply.target.route_epoch += 1;
        assert!(!bound.matches(&reply));
        reply = original.clone();
        reply.viewer.membership_revision += 1;
        assert!(!bound.matches(&reply));
        reply = original;
        reply.session = SessionId::new();
        assert!(!bound.matches(&reply));
        Ok(())
    }
}
