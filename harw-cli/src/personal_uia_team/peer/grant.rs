//! Both local owner authorizations commit to exactly this operation. The
//! payload is never supplied by a model or transferred by the remote service.
use std::num::{NonZeroU32, NonZeroU64};

use harw_core::admission::{IdempotencyKey, idempotent_work_id};
use harw_plan::{Goal, GoalId, GoalStatus, PlanId};
use harw_plan_bridge::team_contribution::{
    ContributionRequest, ContributionSpec, MAX_ARTIFACT_BYTES, MAX_TEAM_BYTES, MAX_WORK_TOKENS,
    MAX_WORK_WALL_SECS, ReturnSchema, TeamError, TeamPeer, TeamResult,
};
use harw_protocol::internal_probe::peer_work::{
    Action, Command, PeerAncestor, PeerEgress, PeerResource, PeerWorkTerms, Ticket, Wire,
    assistant_commitment,
};
use harw_session_host::uia_grants::UNTIL_REVOKED;
use harw_types::{ApprovalActor, ChannelId, ContentDigest, PeerId, WorkspaceId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::Side;

pub(super) const MAX_PARALLEL: usize = 8;
pub(super) const MAX_LEASE_SECS: i64 = 300;
/// A goal has neither a plan nor a step. The request names these instead.
pub(super) const GOAL_PLAN: &str = "goal";
pub(super) const GOAL_STEP: &str = "goal";

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Purpose {
    TextReviewV1,
    /// One analysis or review by the recipient's own model.
    AssistantWorkV1,
}

pub(crate) use harw_protocol::internal_probe::{
    InternalDestination as Destination, InternalEndpoint as Endpoint,
};

fn until_revoked() -> Timestamp {
    UNTIL_REVOKED
}

/// What `request.work` does not say about an analysis or review.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkLimits {
    pub egress: PeerEgress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_micro_usd: Option<NonZeroU64>,
    /// How many further delegations the recipient may start for this work.
    #[serde(default)]
    pub depth: u8,
    /// The requests that led to this one, root first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestry: Vec<PeerAncestor>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub purpose: Purpose,
    pub request: ContributionRequest,
    pub source: Endpoint,
    pub destination: Destination,
    pub recipient_grant_revision: NonZeroU64,
    /// The owner chooses the end. Without one the grant lasts until revoked.
    #[serde(default = "until_revoked")]
    pub expires_at: Timestamp,
    pub team_bytes: NonZeroU64,
    pub team_parallel: NonZeroU32,
    pub allow_origin_cancel: bool,
    /// Present exactly for an analysis or review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<WorkLimits>,
    /// The goal that is handed over. None is the plan step in `request`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<GoalId>,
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
        if let Some(goal) = &self.goal
            && (self.purpose != Purpose::AssistantWorkV1
                || !label(goal.as_str())
                || r.plan_id.as_str() != GOAL_PLAN
                || r.step.as_str() != GOAL_STEP
                || r.plan_revision.value() == 0)
        {
            return Err(TeamError::Denied);
        }
        match self.purpose {
            Purpose::TextReviewV1 if r.work.is_none() && self.limits.is_none() => Ok(()),
            Purpose::TextReviewV1 => Err(TeamError::Denied),
            Purpose::AssistantWorkV1 => self.validate_work(),
        }
    }

    fn validate_work(&self) -> TeamResult<()> {
        let r = &self.request;
        let spec = r.work.as_deref().ok_or(TeamError::Denied)?;
        let terms = self.terms()?.ok_or(TeamError::Denied)?;
        let issuer = assistant_commitment(&r.issuer.instance.key)?;
        let recipient = assistant_commitment(&r.recipient.instance.key)?;
        let bytes = r
            .artifacts()
            .map(|artifact| u64::from(artifact.max_bytes.get()))
            .try_fold(0_u64, u64::checked_add);
        if spec.return_schema != ReturnSchema::FindingsV1
            // They name local work, which means nothing on another gateway.
            || !spec.dependencies.is_empty()
            || !label(&spec.request_id)
            || r.artifacts()
                .any(|artifact| artifact.max_bytes.get() > MAX_ARTIFACT_BYTES)
            || bytes.is_none_or(|bytes| bytes > self.team_bytes.get())
            || spec.max_tokens.get() > MAX_WORK_TOKENS
            || spec.wall_secs.get() > MAX_WORK_WALL_SECS
            || spec.deadline > self.expires_at
            || !terms.valid()
            || terms.refusal(&recipient).is_some()
            || terms.ancestry.iter().any(|step| step.requester == issuer)
        {
            return Err(TeamError::Denied);
        }
        Ok(())
    }

    /// Whether this is still the goal that the owner approved. Recorded
    /// evidence raises its revision, so only the start requires the exact one.
    pub fn check_goal(&self, goal: &Goal, starting: bool) -> TeamResult<()> {
        let spec = self.work().ok_or(TeamError::Denied)?;
        let tenant = &self.request.issuer.instance.key.scope.tenant;
        let statement = goal.statement.trim();
        let open = if starting {
            goal.status == GoalStatus::Active
                && goal.revision == self.request.plan_revision.value()
        } else {
            !matches!(goal.status, GoalStatus::Abandoned | GoalStatus::Superseded)
        };
        let criteria = goal.acceptance_criteria.iter().map(|row| &row.description);
        if self.goal.as_ref() != Some(&goal.id)
            || goal.tenant.as_ref().is_some_and(|owner| owner != tenant)
            || !open
            || statement.is_empty()
            || !spec.brief.starts_with(statement)
            || !spec.criteria.iter().eq(criteria)
        {
            return Err(TeamError::Denied);
        }
        Ok(())
    }

    /// The assignment of an analysis or review.
    pub fn work(&self) -> Option<&ContributionSpec> {
        match self.purpose {
            Purpose::TextReviewV1 => None,
            Purpose::AssistantWorkV1 => self.request.work.as_deref(),
        }
    }

    pub fn wire(&self) -> Wire {
        match self.purpose {
            Purpose::TextReviewV1 => Wire::TextReview,
            Purpose::AssistantWorkV1 => Wire::AssistantWork,
        }
    }

    /// The terms as every command has to repeat them. None for a text review.
    pub fn terms(&self) -> TeamResult<Option<PeerWorkTerms>> {
        match (self.purpose, &self.request.work, &self.limits) {
            (Purpose::TextReviewV1, None, None) => Ok(None),
            (Purpose::AssistantWorkV1, Some(spec), Some(limits)) => Ok(Some(PeerWorkTerms {
                purpose: spec.kind,
                brief: spec.brief.clone(),
                acceptance: spec.criteria.clone(),
                resources: self
                    .request
                    .artifacts()
                    .map(|artifact| PeerResource {
                        digest: artifact.digest,
                        max_bytes: artifact.max_bytes,
                    })
                    .collect(),
                egress: limits.egress,
                max_tokens: spec.max_tokens,
                max_cost_micro_usd: limits.max_cost_micro_usd,
                wall_secs: spec.wall_secs,
                deadline: spec.deadline,
                depth: limits.depth,
                ancestry: limits.ancestry.clone(),
            })),
            _ => Err(TeamError::Denied),
        }
    }

    pub fn command(&self, operation: Action) -> TeamResult<Command> {
        Ok(Command {
            ticket: self.ticket()?,
            operation,
            terms: self.terms()?.map(Box::new),
        })
    }

    /// The bytes that this work reserves.
    pub fn allowance(&self) -> u32 {
        self.request.artifacts().fold(0, |sum, artifact| {
            sum.saturating_add(artifact.max_bytes.get())
        })
    }

    pub fn ancestry(&self) -> &[PeerAncestor] {
        self.limits
            .as_ref()
            .map(|limits| limits.ancestry.as_slice())
            .unwrap_or_default()
    }

    /// This request as the last step in the ancestry of a delegated one.
    pub fn as_ancestor(&self) -> TeamResult<PeerAncestor> {
        let terms = self.terms()?.ok_or(TeamError::Denied)?;
        Ok(PeerAncestor {
            requester: assistant_commitment(&self.request.issuer.instance.key)?,
            operation: self.ticket()?.operation,
            depth: terms.depth,
            max_tokens: terms.max_tokens,
            max_cost_micro_usd: terms.max_cost_micro_usd,
            wall_secs: terms.wall_secs,
            deadline: terms.deadline,
        })
    }

    /// Approved until revoked, so a restarted coordinator does not end it.
    pub fn survives_restart(&self) -> bool {
        self.purpose == Purpose::AssistantWorkV1 && self.expires_at == UNTIL_REVOKED
    }

    // No target, epoch, pin, artifact or retry parameter can create a second
    // slot for an already selected source contribution and occurrence.
    pub fn logical_key(&self) -> TeamResult<ContentDigest> {
        let r = &self.request;
        match &self.goal {
            None => digest(&(
                "harw.peer-work.occurrence/v1",
                &r.issuer.instance.key,
                &r.team_id,
                &r.project,
                &r.plan_id,
                &r.step,
                r.contribution_revision,
                r.occurrence,
            )),
            Some(goal) => digest(&(
                "harw.peer-work.goal-occurrence/v1",
                &r.issuer.instance.key,
                &r.team_id,
                &r.project,
                &r.plan_id,
                &r.step,
                r.contribution_revision,
                r.occurrence,
                goal,
            )),
        }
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
