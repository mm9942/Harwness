//! The shared plan of a team: which step a member could do next, and which
//! finished contribution proves which step.
//!
//! A proposal is only data. It grants nothing, reserves nothing and starts
//! nothing. The owner approves it by the ordinary request for a contribution
//! that [`approval`] builds. Its [`request_id`] commits to the exact proposal.
//! A step without a matching owner grant is still proposed, but cannot be
//! approved.
//!
//! [`link_evidence`] attaches finished results to their steps, and that is the
//! only plan write here. It never changes the status of a step. The checks in
//! a result are untrusted model output and verify no `VerificationStep`, so a
//! receipt alone never completes a step. That stays with the plan tools.
//!
//! Every plan write raises the plan revision, which voids the grants and the
//! open work of the earlier one. Results are therefore linked in one batch and
//! only on an explicit change of the owner.

use std::num::{NonZeroU32, NonZeroU64};

use harw_plan::{
    EvidenceKind, EvidenceRef, FilePlanStore, Plan, PlanAction, PlanApproval, PlanError, PlanId,
    PlanNode, PlanNodeKind, PlanNodeStatus, PlanResult, RevisionId, TaskId,
};
use harw_protocol::uia::{
    AssistantContributionKind, AssistantContributionSpec, AssistantCooperationChange,
    AssistantGroupRole, AssistantInstanceId, AssistantScope,
};
use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    finding_store::offset_from_timestamp,
    team_contribution::{
        ContributionStatus, MAX_WORK_TOKENS, MAX_WORK_WALL_SECS, TeamContributionRow, TeamError,
        TeamGrantRow, TeamLedgerView, TeamLimit, TeamPeer, TeamResult, contribution_handle,
    },
};

/// Every request that approves a proposal starts with it, and no other does.
pub const PROPOSAL_PREFIX: &str = "proposal-";

/// The existing owner grant that a proposal would use.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedGrant {
    pub id: ContentDigest,
    pub revision: NonZeroU64,
}

/// One step of an exact plan revision for one member.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepProposal {
    pub plan: PlanId,
    pub plan_revision: RevisionId,
    pub step: TaskId,
    pub participant: AssistantInstanceId,
    pub kind: AssistantContributionKind,
    /// The artifacts are all those of the grant.
    pub spec: AssistantContributionSpec,
    /// None if no grant of the owner covers the step. Then it is not approvable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<ProposedGrant>,
    pub revision: NonZeroU64,
}

/// What a result was made from.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepSources {
    pub plan_revision: RevisionId,
    /// See [`step_content`]. None if it was not recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentDigest>,
}

/// One finished contribution as evidence for its step.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepEvidence {
    pub step: TaskId,
    pub work: WorkId,
    pub result_digest: ContentDigest,
    pub source_revisions: StepSources,
    /// Whether the plan names exactly this result. None if it is unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked: Option<bool>,
    /// Whether the step or its sources changed since. None if not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
}

/// Everything that [`propose`] decides on. The caller has checked the plan,
/// the team and its members.
pub struct StepPlan<'a> {
    pub plan: &'a Plan,
    pub project: &'a str,
    /// Steps that are ready, not taken and allowed for a contribution.
    pub ready: &'a [&'a PlanNode],
    /// The ledger with exactly the name of the team.
    pub ledger: Option<&'a TeamLedgerView>,
    pub coordinator: &'a TeamPeer,
    /// Without the coordinator.
    pub members: &'a [(TeamPeer, AssistantGroupRole)],
    pub limit: TeamLimit,
    pub now: Timestamp,
}

pub struct Drafted {
    /// All at revision 1. The store of the proposals counts them.
    pub proposals: Vec<StepProposal>,
    /// Ready steps for which no complete proposal is possible.
    pub skipped: Vec<TaskId>,
}

fn node<'a>(plan: &'a Plan, step: &TaskId) -> Option<&'a PlanNode> {
    plan.nodes.iter().find(|node| node.id == *step)
}

/// Same rule as for the steps in the team ledger and the public protocol.
fn label(value: &str) -> bool {
    (1..=96).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn digest(value: &impl Serialize) -> TeamResult<ContentDigest> {
    Ok(ContentDigest::of(&serde_json::to_vec(value)?))
}

/// What a step asks for. Its status, evidence, assignment, wave and times are
/// left out. Invalidating a step always adds a condition, so a step that was
/// reopened afterwards has another content.
fn body(node: &PlanNode) -> impl Serialize + '_ {
    (
        &node.id,
        node.kind,
        &node.objective,
        &node.dependencies,
        (&node.input_contracts, &node.output_contracts),
        (&node.read_scope, &node.write_scope, &node.forbidden_scope),
        &node.acceptance_criteria,
        &node.invalidation_conditions,
    )
}

/// Commits to the content of a step and of the steps it depends on.
///
/// # Errors
/// Fails if the step or a dependency is not part of the plan.
pub fn step_content(plan: &Plan, step: &TaskId) -> TeamResult<ContentDigest> {
    let node_of = |id: &TaskId| node(plan, id).ok_or(TeamError::Denied);
    let selected = node_of(step)?;
    let dependencies = selected
        .dependencies
        .iter()
        .map(|id| node_of(id).map(body))
        .collect::<TeamResult<Vec<_>>>()?;
    digest(&("harw.team.step/v1", &plan.id, body(selected), dependencies))
}

/// The ID of the one request that approves exactly this proposal.
///
/// # Errors
/// Fails if the proposal cannot be encoded.
pub fn request_id(
    owner: &AssistantScope,
    team: &str,
    project: &str,
    proposal: &StepProposal,
) -> TeamResult<String> {
    let commitment = digest(&("harw.team.proposal/v1", owner, team, project, proposal))?;
    Ok(format!("{PROPOSAL_PREFIX}{commitment}"))
}

fn request(
    team: &str,
    request_id: &str,
    grant: &ProposedGrant,
    proposal: &StepProposal,
) -> AssistantCooperationChange {
    AssistantCooperationChange::RequestContribution {
        request_id: request_id.to_owned(),
        group: team.to_owned(),
        grant: grant.id.to_string(),
        grant_revision: grant.revision,
        recipient: proposal.participant.clone(),
        kind: proposal.kind,
        spec: Box::new(proposal.spec.clone()),
    }
}

/// The exact change that approves this proposal. None without a grant.
#[must_use]
pub fn approval(
    team: &str,
    request_id: &str,
    proposal: &StepProposal,
) -> Option<AssistantCooperationChange> {
    let grant = proposal.grant.as_ref()?;
    Some(request(team, request_id, grant, proposal))
}

/// Whether some contribution already did, does or may have done this step.
///
/// Uncertain work counts at every plan revision until the owner cancels it.
/// Failed work and work that never began leave the step free.
#[must_use]
pub fn step_taken(
    views: &[TeamLedgerView],
    project: &str,
    plan: &PlanId,
    plan_revision: RevisionId,
    step: &TaskId,
    except_request_id: Option<&str>,
) -> bool {
    views
        .iter()
        .flat_map(|view| &view.contributions)
        .filter(|row| {
            let request = &row.receipt.request;
            let own = request.work.as_ref().map(|spec| spec.request_id.as_str());
            request.project == project
                && request.plan_id == *plan
                && request.step == *step
                && (except_request_id.is_none() || own != except_request_id)
        })
        .any(|row| match row.receipt.status {
            ContributionStatus::Pending => true,
            ContributionStatus::Admitted
            | ContributionStatus::Verified { .. }
            | ContributionStatus::Cancelled { started: true } => {
                row.receipt.request.plan_revision == plan_revision
            }
            ContributionStatus::Failed
            | ContributionStatus::CancelledBeforeDispatch
            | ContributionStatus::Cancelled { started: false } => false,
        })
}

/// Tokens and seconds that the team has not used or reserved yet.
fn remaining(limit: &TeamLimit, rows: &[TeamContributionRow]) -> (u64, u64) {
    rows.iter()
        .map(TeamContributionRow::reserved_use)
        .try_fold((0_u64, 0_u64), |sum, row| {
            Some((sum.0.checked_add(row.0)?, sum.1.checked_add(row.1)?))
        })
        .map_or((0, 0), |(tokens, wall)| {
            (
                limit.max_tokens.saturating_sub(tokens),
                limit.wall_secs.saturating_sub(wall),
            )
        })
}

/// Choose a member, the assignment and a share of the budget for each ready
/// step. The proposals together stay within the rest of the team budget.
///
/// # Errors
/// Fails if a grant of the ledger cannot be encoded.
pub fn propose(draft: &StepPlan<'_>) -> TeamResult<Drafted> {
    let work: &[TeamContributionRow] = match draft.ledger {
        Some(view) => &view.contributions,
        None => &[],
    };
    let mut left = remaining(&draft.limit, work);
    let mut given = vec![0_usize; draft.members.len()];
    let mut drafted = Drafted {
        proposals: Vec::new(),
        skipped: Vec::new(),
    };
    for (index, step) in draft.ready.iter().enumerate() {
        let open = u64::try_from(draft.ready.len() - index).unwrap_or(u64::MAX);
        match step_proposal(draft, step, left, open, &given)? {
            Some((member, proposal)) => {
                left.0 = left.0.saturating_sub(proposal.spec.max_tokens.get());
                left.1 = left
                    .1
                    .saturating_sub(u64::from(proposal.spec.wall_secs.get()));
                given[member] += 1;
                drafted.proposals.push(proposal);
            }
            None => drafted.skipped.push(step.id.clone()),
        }
    }
    Ok(drafted)
}

/// The best grant for this step with the index of its recipient.
fn usable_grant<'a>(
    draft: &StepPlan<'a>,
    step: &PlanNode,
    preferred: AssistantGroupRole,
) -> TeamResult<Option<(usize, &'a TeamGrantRow)>> {
    let Some(ledger) = draft.ledger else {
        return Ok(None);
    };
    let mut usable = Vec::new();
    for row in &ledger.grants {
        let grant = &row.grant;
        let recipient = draft
            .members
            .iter()
            .position(|(peer, _)| *peer == grant.recipient);
        let Some(member) = recipient else {
            continue;
        };
        let handle = contribution_handle(grant)?;
        if grant.work.is_some()
            && grant.project == draft.project
            && grant.plan_id == draft.plan.id
            && grant.plan_revision == draft.plan.revision
            && grant.step == step.id
            && !grant.revoked
            && grant.expires_at > draft.now
            && grant.issuer == *draft.coordinator
            && !ledger.contributions.iter().any(|work| work.id == handle)
        {
            let order = (
                draft.members[member].1 != preferred,
                grant.occurrence,
                grant.contribution_revision,
                handle,
            );
            usable.push((order, member, row));
        }
    }
    Ok(usable
        .into_iter()
        .min_by_key(|(order, ..)| *order)
        .map(|(_, member, row)| (member, row)))
}

/// None if the step cannot be proposed completely. No criterion is ever cut
/// or dropped. `open` counts the steps that still share `left`.
fn step_proposal(
    draft: &StepPlan<'_>,
    step: &PlanNode,
    left: (u64, u64),
    open: u64,
    given: &[usize],
) -> TeamResult<Option<(usize, StepProposal)>> {
    let (preferred, own_kind) = match step.kind {
        PlanNodeKind::Verification => (
            AssistantGroupRole::Reviewer,
            AssistantContributionKind::Review,
        ),
        _ => (
            AssistantGroupRole::Contributor,
            AssistantContributionKind::Analysis,
        ),
    };
    let granted = usable_grant(draft, step, preferred)?
        .and_then(|(member, row)| Some((member, row, row.grant.work.as_ref()?)));
    let (member, kind, tokens, wall) = match granted {
        Some((member, _, terms)) => (
            member,
            terms.kind,
            left.0.min(terms.max_tokens.get()),
            left.1.min(u64::from(terms.wall_secs.get())),
        ),
        None => {
            let member = (0..draft.members.len())
                .min_by_key(|&index| (draft.members[index].1 != preferred, given[index], index));
            let Some(member) = member else {
                return Ok(None);
            };
            (
                member,
                own_kind,
                (left.0 / open).min(MAX_WORK_TOKENS),
                (left.1 / open).min(u64::from(MAX_WORK_WALL_SECS)),
            )
        }
    };
    let wall = u32::try_from(wall).ok().and_then(NonZeroU32::new);
    let (Some(max_tokens), Some(wall_secs)) = (NonZeroU64::new(tokens), wall) else {
        return Ok(None);
    };
    let deadline = granted.map_or(draft.limit.deadline, |(_, row, _)| {
        draft.limit.deadline.min(row.grant.expires_at)
    });
    let proposal = StepProposal {
        plan: draft.plan.id.clone(),
        plan_revision: draft.plan.revision,
        step: step.id.clone(),
        participant: draft.members[member].0.instance.key.instance_id.clone(),
        kind,
        spec: AssistantContributionSpec {
            brief: step.objective.clone(),
            criteria: step
                .acceptance_criteria
                .iter()
                .map(|criterion| criterion.description.clone())
                .collect(),
            // The plan already requires every dependency to be completed.
            dependencies: Vec::new(),
            artifacts: granted.map_or_else(Vec::new, |(_, row, _)| {
                row.grant
                    .artifacts()
                    .map(|artifact| artifact.digest)
                    .collect()
            }),
            max_tokens,
            wall_secs,
            deadline,
        },
        grant: granted.map(|(_, row, _)| ProposedGrant {
            id: row.id,
            revision: row.grant.revision,
        }),
        revision: NonZeroU64::MIN,
    };
    // Only the texts and limits are checked, so any well-formed grant will do.
    let grant = proposal.grant.clone().unwrap_or(ProposedGrant {
        id: ContentDigest::of(b"harw.team.proposal-check/v1"),
        revision: NonZeroU64::MIN,
    });
    let complete = deadline > draft.now
        && label(step.id.as_str())
        && request("team", "check", &grant, &proposal)
            .validate()
            .is_ok();
    Ok(complete.then_some((member, proposal)))
}

/// Whether the step still exists and rests on completed steps only.
fn usable(plan: &Plan, step: &TaskId) -> bool {
    node(plan, step).is_some_and(|selected| {
        !matches!(
            selected.status,
            PlanNodeStatus::Superseded | PlanNodeStatus::Invalidated
        ) && selected
            .dependencies
            .iter()
            .all(|id| node(plan, id).is_some_and(|other| other.status == PlanNodeStatus::Completed))
    })
}

/// The evidence of one finished contribution against the present plan. None if
/// the contribution is not finished or has no work ID.
///
/// Without a link a result belongs to exactly the plan revision of its
/// request. Once linked it stays valid through later revisions, as long as the
/// recorded content of its step and dependencies is still the same.
#[must_use]
pub fn evidence(
    plan: Option<&Plan>,
    row: &TeamContributionRow,
    recorded: Option<&StepSources>,
) -> Option<StepEvidence> {
    let ContributionStatus::Verified { evidence } = row.receipt.status else {
        return None;
    };
    let work = row.work.clone()?;
    let request = &row.receipt.request;
    let step = &request.step;
    let recorded = recorded.filter(|sources| sources.plan_revision == request.plan_revision);
    let content = plan.and_then(|plan| step_content(plan, step).ok());
    let original = plan.is_some_and(|plan| plan.revision == request.plan_revision);
    let linked = plan.map(|plan| {
        node(plan, step).is_some_and(|node| {
            node.evidence.iter().any(|row| {
                row.kind == EvidenceKind::Job
                    && row.locator == work.as_str()
                    && row.digest == Some(evidence.digest)
            })
        })
    });
    let unchanged = linked == Some(true)
        && content.is_some()
        && recorded.is_some_and(|sources| sources.content == content);
    Some(StepEvidence {
        step: step.clone(),
        result_digest: evidence.digest,
        source_revisions: recorded.cloned().unwrap_or(StepSources {
            plan_revision: request.plan_revision,
            content: content.filter(|_| original),
        }),
        linked,
        stale: plan.map(|plan| !usable(plan, step) || !(original || unchanged)),
        work,
    })
}

/// Whether this result can be attached to its step in this plan revision. A
/// step that already names the work with another digest is refused.
#[must_use]
pub fn linkable(plan: &Plan, row: &StepEvidence) -> bool {
    let sources = &row.source_revisions;
    row.linked == Some(false)
        && row.stale == Some(false)
        && sources.plan_revision == plan.revision
        && sources.content.is_some()
        && step_content(plan, &row.step).ok() == sources.content
        && usable(plan, &row.step)
        && node(plan, &row.step).is_some_and(|node| {
            !node
                .evidence
                .iter()
                .any(|other| other.kind == EvidenceKind::Job && other.locator == row.work.as_str())
        })
}

/// Attach finished results to their steps in one batch and return the new plan
/// revision. The status of the steps stays as it is.
///
/// The evidence is a `Job`. A `Finding` would also count as a fresh
/// exploration. `current` is checked again under the plan lock directly before
/// the commit, and must not use this store.
///
/// # Errors
/// Refuses another revision, a plan that is not active, archived or not yet
/// confirmed, and rows that are not [`linkable`]. `StoreContended` also stands
/// for `current` being false. A `CommitIndeterminate` must not be repeated.
pub fn link_evidence(
    store: &FilePlanStore,
    plan: &PlanId,
    expected: RevisionId,
    rows: &[StepEvidence],
    actor: &str,
    now: Timestamp,
    current: &dyn Fn() -> bool,
) -> PlanResult<RevisionId> {
    let actions = rows
        .iter()
        .map(|row| PlanAction::AttachEvidence {
            id: row.step.clone(),
            evidence: EvidenceRef {
                kind: EvidenceKind::Job,
                locator: row.work.as_str().to_owned(),
                attached_at: offset_from_timestamp(now),
                actor: actor.to_owned(),
                digest: Some(row.result_digest),
            },
        })
        .collect();
    let written = store.apply_current_checked(
        plan,
        actions,
        actor,
        expected,
        &|plan, meta, _| {
            if meta.archived || meta.approval == PlanApproval::Proposed {
                return Err(PlanError::PlanNotFound);
            }
            match rows.iter().find(|row| !linkable(plan, row)) {
                Some(row) => Err(PlanError::NodeSealed {
                    id: row.step.clone(),
                }),
                None => Ok(()),
            }
        },
        &|| {
            if current() {
                Ok(())
            } else {
                Err(PlanError::StoreContended)
            }
        },
    )?;
    Ok(written.revision)
}

#[cfg(test)]
mod tests {
    use harw_plan::{
        Criterion, InvalidationCondition, NodePatch, PlanStore as _,
        testing::{base_node, base_plan, task_ids},
    };
    use harw_protocol::uia::{AssistantInstanceKey, AssistantInstanceRef, CoordinatorRef};
    use harw_types::{NodeId, TenantId};

    use super::*;
    use crate::team_contribution::{
        ApprovedArtifact, ArtifactRead, ContributionApproval, ContributionReceipt,
        ContributionRequest, ContributionSpec, PeerReadGrant, ReturnSchema, WorkTerms,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn count(value: u64) -> TestResult<NonZeroU64> {
        Ok(NonZeroU64::new(value).ok_or("count")?)
    }

    fn scope() -> TestResult<AssistantScope> {
        Ok(AssistantScope {
            issuer: NodeId::try_from_str("owner")?,
            issuer_key_fingerprint: [1; 32],
            tenant: TenantId::try_from_str("tenant")?,
            user_id: "operator".into(),
        })
    }

    fn peer(name: &str) -> TestResult<TeamPeer> {
        Ok(TeamPeer {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: scope()?,
                    instance_id: AssistantInstanceId::parse(name)?,
                },
                coordinator: CoordinatorRef {
                    node: NodeId::try_from_str("home")?,
                    key_fingerprint: [2; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            config_revision: NonZeroU64::MIN,
        })
    }

    fn step(id: &str, kind: PlanNodeKind, status: PlanNodeStatus) -> PlanNode {
        PlanNode {
            kind,
            status,
            write_scope: Vec::new(),
            objective: format!("Look at {id}"),
            ..base_node(id)
        }
    }

    /// `routes` and `check` are ready and depend on the completed `map`.
    fn plan() -> Plan {
        let mut plan = base_plan();
        plan.revision = RevisionId::new(4);
        let map = step("map", PlanNodeKind::Analysis, PlanNodeStatus::Completed);
        let mut routes = step("routes", PlanNodeKind::Analysis, PlanNodeStatus::Ready);
        let mut check = step("check", PlanNodeKind::Verification, PlanNodeStatus::Ready);
        routes.dependencies = task_ids(["map"]);
        check.dependencies = task_ids(["map"]);
        plan.nodes = vec![map, routes, check];
        plan
    }

    fn grant(step: &str, recipient: &str, occurrence: u64) -> TestResult<PeerReadGrant> {
        let artifact = |content: &[u8]| -> TestResult<ApprovedArtifact> {
            Ok(ApprovedArtifact {
                digest: ContentDigest::of(content),
                max_bytes: NonZeroU32::new(8).ok_or("limit")?,
            })
        };
        Ok(PeerReadGrant {
            team_id: "travel".into(),
            project: "trip".into(),
            plan_id: base_plan().id,
            plan_revision: RevisionId::new(4),
            step: TaskId::new(step),
            contribution_revision: NonZeroU64::MIN,
            occurrence: count(occurrence)?,
            issuer: peer("one")?,
            recipient: peer(recipient)?,
            artifact: artifact(b"route")?,
            revision: count(3)?,
            expires_at: at(500)?,
            team_bytes: count(1000)?,
            revoked: false,
            work: Some(WorkTerms {
                kind: AssistantContributionKind::Review,
                artifacts: vec![artifact(b"map")?],
                max_tokens: count(400)?,
                wall_secs: NonZeroU32::new(100).ok_or("wall")?,
            }),
        })
    }

    fn grant_row(grant: PeerReadGrant) -> TestResult<TeamGrantRow> {
        let id = digest(&("grant", &grant.step, grant.occurrence))?;
        Ok(TeamGrantRow { id, grant })
    }

    fn work(
        grant: &PeerReadGrant,
        request_id: &str,
        status: ContributionStatus,
    ) -> TestResult<TeamContributionRow> {
        let terms = grant.work.as_ref().ok_or("terms")?;
        let spec = ContributionSpec {
            request_id: request_id.into(),
            kind: terms.kind,
            return_schema: ReturnSchema::FindingsV1,
            brief: "Compare".into(),
            criteria: Vec::new(),
            dependencies: Vec::new(),
            artifacts: terms.artifacts.clone(),
            max_tokens: terms.max_tokens,
            wall_secs: terms.wall_secs,
            deadline: at(400)?,
        };
        Ok(TeamContributionRow {
            id: contribution_handle(grant)?,
            revision: NonZeroU64::MIN,
            receipt: ContributionReceipt {
                request: ContributionRequest::for_grant(grant, Some(Box::new(spec))),
                intent: ContentDigest::of(b"intent"),
                reserved_bytes: 16,
                status,
            },
            approval: ContributionApproval::Current,
            work: Some(WorkId::try_from_str("work:1")?),
            running: false,
            updated_at: None,
            output: None,
            tokens: Some(100),
            wall_secs: Some(10),
            open_dependencies: false,
        })
    }

    fn view(
        grants: Vec<PeerReadGrant>,
        contributions: Vec<TeamContributionRow>,
    ) -> TestResult<TeamLedgerView> {
        Ok(TeamLedgerView {
            team_id: "travel".into(),
            grants: grants
                .into_iter()
                .map(grant_row)
                .collect::<TestResult<_>>()?,
            contributions,
        })
    }

    fn verified() -> ContributionStatus {
        ContributionStatus::Verified {
            evidence: ArtifactRead {
                digest: ContentDigest::of(b"result"),
                bytes: 6,
            },
        }
    }

    fn draft(plan: &Plan, ledger: Option<&TeamLedgerView>, tokens: u64) -> TestResult<Drafted> {
        let ready: Vec<&PlanNode> = plan
            .nodes
            .iter()
            .filter(|node| node.status == PlanNodeStatus::Ready)
            .collect();
        Ok(propose(&StepPlan {
            plan,
            project: "trip",
            ready: &ready,
            ledger,
            coordinator: &peer("one")?,
            members: &[
                (peer("two")?, AssistantGroupRole::Contributor),
                (peer("three")?, AssistantGroupRole::Reviewer),
            ],
            limit: TeamLimit {
                max_tokens: tokens,
                wall_secs: 1000,
                deadline: at(900)?,
            },
            now: at(10)?,
        })?)
    }

    #[test]
    fn a_step_prefers_an_existing_grant_and_is_not_approvable_without_one() -> TestResult {
        let plan = plan();
        let without = draft(&plan, None, 1000)?;
        assert!(without.skipped.is_empty());
        let [routes, check] = without.proposals.as_slice() else {
            return Err("two proposals".into());
        };
        // The role decides who is asked, and nobody gets a right by that.
        assert_eq!(routes.participant.as_str(), "two");
        assert_eq!(check.participant.as_str(), "three");
        assert!(routes.kind == AssistantContributionKind::Analysis);
        assert!(check.kind == AssistantContributionKind::Review);
        for proposal in [routes, check] {
            assert!(proposal.grant.is_none() && proposal.spec.artifacts.is_empty());
            assert!(approval("travel", "proposal-1", proposal).is_none());
        }

        // The recipient with the wrong role is still taken, for its grant.
        let ledger = view(
            vec![grant("routes", "three", 2)?, grant("routes", "three", 1)?],
            vec![],
        )?;
        let drafted = draft(&plan, Some(&ledger), 1000)?;
        let routes = &drafted.proposals[0];
        assert_eq!(routes.participant.as_str(), "three");
        assert!(routes.kind == AssistantContributionKind::Review);
        assert_eq!(routes.spec.artifacts.len(), 2);
        assert_eq!(routes.spec.deadline, at(500)?);
        assert_eq!(routes.spec.brief, "Look at routes");
        let named = routes.grant.as_ref().ok_or("grant")?;
        assert_eq!((named.id, named.revision.get()), (ledger.grants[1].id, 3));
        let id = request_id(&scope()?, "travel", "trip", routes)?;
        let change = approval("travel", &id, routes).ok_or("approval")?;
        change.validate()?;
        assert!(matches!(
            change,
            AssistantCooperationChange::RequestContribution { grant, grant_revision, .. }
                if grant == named.id.to_string() && grant_revision == named.revision
        ));
        Ok(())
    }

    #[test]
    fn grants_that_do_not_fit_are_never_proposed() -> TestResult {
        let plan = plan();
        let changed = |change: fn(&mut PeerReadGrant)| -> TestResult<PeerReadGrant> {
            let mut grant = grant("routes", "two", 1)?;
            change(&mut grant);
            Ok(grant)
        };
        let mut foreign = grant("routes", "two", 1)?;
        foreign.issuer = peer("three")?;
        let mut expired = grant("routes", "two", 1)?;
        expired.expires_at = at(10)?;
        let mut restarted = grant("routes", "two", 1)?;
        restarted.recipient.instance.coordinator.epoch = count(2)?;
        for grant in [
            foreign,
            expired,
            restarted,
            grant("check", "two", 1)?,
            grant("routes", "stranger", 1)?,
            changed(|grant| grant.revoked = true)?,
            changed(|grant| grant.work = None)?,
            changed(|grant| grant.project = "other".into())?,
            changed(|grant| grant.plan_revision = RevisionId::new(3))?,
        ] {
            let ledger = view(vec![grant], vec![])?;
            let drafted = draft(&plan, Some(&ledger), 1000)?;
            assert!(drafted.proposals[0].grant.is_none());
        }
        let used = grant("routes", "two", 1)?;
        let failed = work(&used, "ask-1", ContributionStatus::Failed)?;
        let ledger = view(vec![used], vec![failed])?;
        let drafted = draft(&plan, Some(&ledger), 1000)?;
        assert!(drafted.proposals[0].grant.is_none());
        Ok(())
    }

    #[test]
    fn all_proposals_together_stay_within_the_rest_of_the_budget() -> TestResult {
        let plan = plan();
        let earlier = grant("map", "two", 1)?;
        let ledger = view(
            vec![grant("routes", "two", 1)?],
            vec![work(&earlier, "ask-1", ContributionStatus::Pending)?],
        )?;
        for tokens in [401, 500, 801, 1201, 5000] {
            let drafted = draft(&plan, Some(&ledger), tokens)?;
            let given: u64 = drafted
                .proposals
                .iter()
                .map(|row| row.spec.max_tokens.get())
                .sum();
            // 400 tokens are reserved by the uncertain work.
            assert!(given <= tokens - 400, "{tokens}");
            assert!(drafted.proposals[0].spec.max_tokens.get() <= 400);
        }
        let empty = draft(&plan, Some(&ledger), 400)?;
        assert!(empty.proposals.is_empty());
        assert_eq!(empty.skipped, task_ids(["routes", "check"]));
        // Without a grant the open steps share the rest.
        let shared = draft(&plan, None, 1000)?;
        assert_eq!(shared.proposals[0].spec.max_tokens.get(), 500);
        assert_eq!(shared.proposals[1].spec.max_tokens.get(), 500);
        Ok(())
    }

    #[test]
    fn a_step_with_unusable_criteria_is_skipped_and_never_cut() -> TestResult {
        let criteria = |texts: &[&str]| -> Vec<Criterion> {
            texts
                .iter()
                .map(|text| Criterion {
                    description: (*text).to_owned(),
                    verification: Vec::new(),
                })
                .collect()
        };
        let long = "a".repeat(257);
        let mut plan = plan();
        for (texts, accepted) in [
            (vec!["Times fit", "Prices fit"], true),
            (vec!["Times fit", "Times fit"], false),
            (vec![long.as_str()], false),
            (vec!["1", "2", "3", "4", "5", "6", "7", "8", "9"], false),
        ] {
            plan.nodes[1].acceptance_criteria = criteria(&texts);
            let drafted = draft(&plan, None, 1000)?;
            assert_eq!(drafted.skipped.is_empty(), accepted);
            if accepted {
                assert_eq!(drafted.proposals[0].spec.criteria, texts);
            }
        }
        plan.nodes[1].acceptance_criteria.clear();
        plan.nodes[1].id = TaskId::new("not a label");
        assert_eq!(draft(&plan, None, 1000)?.skipped.len(), 1);
        Ok(())
    }

    #[test]
    fn uncertain_work_takes_its_step_at_every_revision() -> TestResult {
        let grant = grant("routes", "two", 1)?;
        let taken = |status, revision, step: &str, except| -> TestResult<bool> {
            let views = [view(vec![], vec![work(&grant, "ask-1", status)?])?];
            Ok(step_taken(
                &views,
                "trip",
                &grant.plan_id,
                RevisionId::new(revision),
                &TaskId::new(step),
                except,
            ))
        };
        for (status, now, later) in [
            (ContributionStatus::Pending, true, true),
            (ContributionStatus::Admitted, true, false),
            (verified(), true, false),
            (ContributionStatus::Cancelled { started: true }, true, false),
            (
                ContributionStatus::Cancelled { started: false },
                false,
                false,
            ),
            (ContributionStatus::CancelledBeforeDispatch, false, false),
            (ContributionStatus::Failed, false, false),
        ] {
            assert_eq!(taken(status, 4, "routes", None)?, now);
            assert_eq!(taken(status, 5, "routes", None)?, later);
            assert_eq!(taken(status, 4, "routes", Some("ask-2"))?, now);
            assert!(!taken(status, 4, "routes", Some("ask-1"))?);
            assert!(!taken(status, 4, "check", None)?);
        }
        Ok(())
    }

    #[test]
    fn a_request_id_commits_to_the_whole_proposal() -> TestResult {
        let plan = plan();
        let ledger = view(vec![grant("routes", "two", 1)?], vec![])?;
        let proposal = draft(&plan, Some(&ledger), 1000)?.proposals.remove(0);
        let owner = scope()?;
        let id = request_id(&owner, "travel", "trip", &proposal)?;
        assert!(id.starts_with(PROPOSAL_PREFIX) && id.len() == 73);
        assert_eq!(request_id(&owner, "travel", "trip", &proposal)?, id);
        let mut foreign = owner.clone();
        foreign.user_id = "other".into();
        let mut others = vec![
            request_id(&foreign, "travel", "trip", &proposal)?,
            request_id(&owner, "other", "trip", &proposal)?,
            request_id(&owner, "travel", "other", &proposal)?,
        ];
        let changes: [fn(&mut StepProposal); 7] = [
            |row| row.plan_revision = RevisionId::new(5),
            |row| row.step = TaskId::new("check"),
            |row| row.kind = AssistantContributionKind::Analysis,
            |row| row.spec.brief.push('.'),
            |row| row.spec.artifacts.clear(),
            |row| row.grant = None,
            |row| row.revision = NonZeroU64::MIN.saturating_add(1),
        ];
        for change in changes {
            let mut other = proposal.clone();
            change(&mut other);
            others.push(request_id(&owner, "travel", "trip", &other)?);
        }
        assert!(!others.contains(&id));
        Ok(())
    }

    #[test]
    fn the_content_of_a_step_covers_its_dependencies_but_no_progress() -> TestResult {
        let step = TaskId::new("routes");
        let content = step_content(&plan(), &step)?;
        let progress: [fn(&mut Plan); 4] = [
            |plan| plan.nodes[1].status = PlanNodeStatus::Completed,
            |plan| plan.nodes[1].wave = Some(2),
            |plan| plan.revision = RevisionId::new(9),
            |plan| plan.nodes[2].objective.push('.'),
        ];
        for change in progress {
            let mut other = plan();
            change(&mut other);
            assert_eq!(step_content(&other, &step)?, content);
        }
        let changes: [fn(&mut Plan); 4] = [
            |plan| plan.nodes[0].objective.push('.'),
            |plan| plan.nodes[1].objective.push('.'),
            |plan| plan.nodes[1].dependencies.clear(),
            |plan| {
                plan.nodes[1]
                    .invalidation_conditions
                    .push(InvalidationCondition::ManualInvalidate);
            },
        ];
        for change in changes {
            let mut other = plan();
            change(&mut other);
            assert_ne!(step_content(&other, &step)?, content);
        }
        let mut missing = plan();
        missing.nodes.remove(0);
        assert!(step_content(&missing, &step).is_err());
        assert!(step_content(&plan(), &TaskId::new("gone")).is_err());
        Ok(())
    }

    #[test]
    fn evidence_becomes_stale_with_its_sources() -> TestResult {
        let row = work(&grant("routes", "two", 1)?, "ask-1", verified())?;
        let present = plan();
        let seen = |plan: Option<&Plan>, recorded: Option<&StepSources>| {
            evidence(plan, &row, recorded).ok_or("evidence")
        };
        let fresh = seen(Some(&present), None)?;
        assert_eq!((fresh.linked, fresh.stale), (Some(false), Some(false)));
        let sources = fresh.source_revisions.clone();
        assert!(sources.content.is_some());
        let unknown = seen(None, None)?;
        assert_eq!((unknown.linked, unknown.stale), (None, None));

        let mut later = present.clone();
        later.revision = RevisionId::new(5);
        assert_eq!(seen(Some(&later), None)?.stale, Some(true));
        assert!(seen(Some(&later), None)?.source_revisions.content.is_none());
        later.nodes[1].evidence.push(EvidenceRef {
            kind: EvidenceKind::Job,
            locator: "work:1".into(),
            attached_at: offset_from_timestamp(at(10)?),
            actor: "owner".into(),
            digest: Some(fresh.result_digest),
        });
        let linked = seen(Some(&later), Some(&sources))?;
        assert_eq!((linked.linked, linked.stale), (Some(true), Some(false)));
        assert_eq!(seen(Some(&later), None)?.stale, Some(true));

        let changes: [fn(&mut Plan); 4] = [
            |plan| plan.nodes[0].objective.push('.'),
            |plan| plan.nodes[0].status = PlanNodeStatus::Draft,
            |plan| plan.nodes[1].status = PlanNodeStatus::Superseded,
            |plan| {
                plan.nodes.remove(1);
            },
        ];
        for change in changes {
            let mut other = later.clone();
            change(&mut other);
            assert_eq!(seen(Some(&other), Some(&sources))?.stale, Some(true));
        }
        let open = work(
            &grant("routes", "two", 1)?,
            "ask-1",
            ContributionStatus::Pending,
        )?;
        assert!(evidence(Some(&present), &open, None).is_none());
        Ok(())
    }

    #[test]
    fn linking_records_evidence_and_never_completes_a_step() -> TestResult {
        let directory = tempfile::tempdir()?;
        let store = FilePlanStore::new(directory.path())?;
        let plan = base_plan().id;
        let mut routes = step("routes", PlanNodeKind::Analysis, PlanNodeStatus::Draft);
        routes.objective = "Compare the routes".into();
        for action in [
            PlanAction::Create {
                plan_id: plan.clone(),
                goal: "Plan the trip".into(),
            },
            PlanAction::AddNode { node: routes },
            PlanAction::SetStatus {
                id: TaskId::new("routes"),
                status: PlanNodeStatus::Ready,
                reason: None,
            },
        ] {
            store.apply(action, "test")?;
        }
        let before = store.current()?;
        let mut granted = grant("routes", "two", 1)?;
        granted.plan_revision = before.revision;
        let row = work(&granted, "ask-1", verified())?;
        let rows = [evidence(Some(&before), &row, None).ok_or("evidence")?];
        let now = at(10)?;
        let link = |expected, rows: &[StepEvidence], live: bool| {
            link_evidence(&store, &plan, expected, rows, "owner", now, &|| live)
        };
        assert!(matches!(
            link(before.revision.next(), &rows, true),
            Err(PlanError::RevisionConflict { .. })
        ));
        assert!(matches!(
            link(before.revision, &rows, false),
            Err(PlanError::StoreContended)
        ));
        let mut changed = rows.clone();
        changed[0].source_revisions.content = Some(ContentDigest::of(b"other"));
        assert!(link(before.revision, &changed, true).is_err());
        store.set_approval(&plan, PlanApproval::Proposed, "test")?;
        assert!(link(before.revision, &rows, true).is_err());
        store.set_approval(&plan, PlanApproval::Confirmed, "test")?;
        assert_eq!(store.current()?.revision, before.revision);

        let revision = link(before.revision, &rows, true)?;
        let after = store.current()?;
        assert!(revision > before.revision && after.revision == revision);
        assert_eq!(after.nodes[0].status, PlanNodeStatus::Ready);
        let sources = &rows[0].source_revisions;
        let linked = evidence(Some(&after), &row, Some(sources)).ok_or("linked")?;
        assert_eq!((linked.linked, linked.stale), (Some(true), Some(false)));
        assert!(!linkable(&after, &linked));
        assert!(link(before.revision, &rows, true).is_err());

        store.apply(
            PlanAction::UpdateNode {
                id: TaskId::new("routes"),
                patch: NodePatch {
                    objective: Some("Compare the trains".into()),
                    ..NodePatch::default()
                },
            },
            "test",
        )?;
        let moved = store.current()?;
        let linked = evidence(Some(&moved), &row, Some(sources)).ok_or("linked")?;
        assert_eq!((linked.linked, linked.stale), (Some(true), Some(true)));
        Ok(())
    }
}
