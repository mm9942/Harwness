//! Both local owner authorizations commit to exactly this operation. The
//! payload is never supplied by a model or transferred by the remote service.
use std::num::{NonZeroU32, NonZeroU64};

use harw_core::admission::{IdempotencyKey, idempotent_work_id};
use harw_plan::PlanId;
use harw_plan_bridge::team_contribution::{
    ContributionRequest, MAX_ARTIFACT_BYTES, MAX_TEAM_BYTES, TeamError, TeamPeer, TeamResult,
};
use harw_protocol::internal_probe::peer_work::Ticket;
use harw_types::{ApprovalActor, ChannelId, ContentDigest, PeerId, WorkspaceId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::Side;

pub(super) const MAX_PARALLEL: usize = 8;
pub(super) const MAX_LEASE_SECS: i64 = 300;

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Purpose {
    TextReviewV1,
}

pub(crate) use harw_protocol::internal_probe::{
    InternalDestination as Destination, InternalEndpoint as Endpoint,
};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub purpose: Purpose,
    pub request: ContributionRequest,
    pub source: Endpoint,
    pub destination: Destination,
    pub recipient_grant_revision: NonZeroU64,
    pub expires_at: Timestamp,
    pub team_bytes: NonZeroU64,
    pub team_parallel: NonZeroU32,
    pub allow_origin_cancel: bool,
}

fn label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

fn digest(value: &impl Serialize) -> TeamResult<ContentDigest> {
    Ok(ContentDigest::of(&serde_json::to_vec(value)?))
}

impl Grant {
    pub fn party(&self, side: Side) -> &TeamPeer {
        match side {
            Side::Origin => &self.request.issuer,
            Side::Recipient => &self.request.recipient,
        }
    }

    pub fn revision(&self, side: Side) -> NonZeroU64 {
        match side {
            Side::Origin => self.request.grant_revision,
            Side::Recipient => self.recipient_grant_revision,
        }
    }

    pub fn validate(&self) -> TeamResult<()> {
        let r = &self.request;
        let a = &r.issuer.instance;
        let b = &r.recipient.instance;
        let destination = &self.destination.identity;
        // Each separate catalog is issued by its own Client coordinator.
        // Match the exact tenant/user pair and require both owners to bind
        // both Client references to different Internal service identities.
        // Two instances on one coordinator are never a remote pair. They use
        // the explicit local case, `TeamContributionStore::submit`, so this
        // rule must stay as strict as it is.
        if a.validate().is_err()
            || b.validate().is_err()
            || a.key.instance_id == b.key.instance_id
            || a.key.scope.tenant != b.key.scope.tenant
            || a.key.scope.user_id != b.key.scope.user_id
            || a.coordinator.node == b.coordinator.node
            || a.coordinator.key_fingerprint == b.coordinator.key_fingerprint
            || self.source.node == destination.node
            || self.source.key_fingerprint == destination.key_fingerprint
            || self.destination.locator_digest.as_bytes() == &[0u8; 32]
            || harw_onion::OnionServiceId::new(self.destination.service.clone()).is_err()
            || !label(&r.team_id)
            || !label(&r.project)
            || !label(r.step.as_str())
            || PlanId::parse(r.plan_id.as_str()).is_err()
            || r.artifact.digest.as_bytes() == &[0u8; 32]
            || r.artifact.max_bytes.get() > MAX_ARTIFACT_BYTES
            || u64::from(r.artifact.max_bytes.get()) > self.team_bytes.get()
            || self.team_bytes.get() > MAX_TEAM_BYTES
            || self.team_parallel.get() as usize > MAX_PARALLEL
        {
            return Err(TeamError::Denied);
        }
        for party in [a, b] {
            if party.key.scope.issuer != party.coordinator.node
                || party.key.scope.issuer_key_fingerprint != party.coordinator.key_fingerprint
                || [&self.source, destination].iter().any(|internal| {
                    internal.node == party.coordinator.node
                        || internal.key_fingerprint.as_bytes() == &party.coordinator.key_fingerprint
                        || internal.key_fingerprint.as_bytes() == &[0u8; 32]
                })
            {
                return Err(TeamError::Denied);
            }
        }
        Ok(())
    }

    // No target, epoch, pin, artifact or retry parameter can create a second
    // slot for an already selected source contribution and occurrence.
    pub fn logical_key(&self) -> TeamResult<ContentDigest> {
        let r = &self.request;
        digest(&(
            "harw.peer-work.occurrence/v1",
            &r.issuer.instance.key,
            &r.team_id,
            &r.project,
            &r.plan_id,
            &r.step,
            r.contribution_revision,
            r.occurrence,
        ))
    }

    pub fn actor(&self) -> TeamResult<ApprovalActor> {
        let id = digest(&(
            "harw.peer-work.actor/v1",
            &self.request.issuer.instance.key,
            &self.source,
        ))?;
        Ok(ApprovalActor::ChannelPeer {
            channel: ChannelId::from_str("personal-uia-internal-v1"),
            peer: PeerId::from_str(id.to_string()),
        })
    }

    pub fn workspace(&self) -> TeamResult<WorkspaceId> {
        let id = digest(&(
            "harw.peer-work.workspace/v1",
            &self.request.recipient.instance.key,
        ))?;
        Ok(WorkspaceId::from_str(format!("review-{id}")))
    }

    pub fn key(&self) -> TeamResult<IdempotencyKey> {
        IdempotencyKey::parse(&self.logical_key()?.to_string()).map_err(|_| TeamError::Denied)
    }

    pub fn ticket(&self) -> TeamResult<Ticket> {
        self.validate()?;
        Ok(Ticket {
            recipient: self.request.recipient.instance.key.instance_id.clone(),
            logical_key: self.logical_key()?,
            operation: digest(&("harw.peer-work.operation/v1", self))?,
            work_id: idempotent_work_id(
                &self.request.recipient.instance.key.scope.tenant,
                &self.workspace()?,
                &self.actor()?,
                &self.key()?,
            ),
            attempt: NonZeroU32::MIN,
        })
    }
}
