//! The shared plan of a team: suggested steps, their approval by the owner and
//! the link from a finished result to its step.
//!
//! A proposal is stored data and gives no right. Its approval is the ordinary
//! request for a contribution, so an existing, current and unused owner grant
//! is needed and every limit of the grant and the team still applies. Nothing
//! here creates, renews or widens a grant. A step with work that is unclear is
//! neither proposed nor approved again until the owner cancelled that work.
//!
//! Linking raises the plan revision, which ends the grants and the open work of
//! the earlier one. It is an explicit change of the owner and refused while
//! such work runs or can still start. It never changes the status of a step.
//!
//! Locks are only tried, in the order teams, assistants, plan and ledger.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    path::Path,
};

use clap::{Args, Subcommand};
use harw_ops::work_driver::work_driver_team_ready_nodes;
use harw_plan::{
    FilePlanStore, Plan, PlanApproval, PlanError, PlanId, PlanNode, PlanResult, PlanStore as _,
    RevisionId, TaskId,
};
use harw_plan_bridge::{
    team_contribution::{
        ContributionApproval, ContributionRequest, ContributionStatus, TeamContributionRow,
        TeamLedgerView, TeamPeer, asking_group, contribution_handle,
    },
    team_plan::{
        Drafted, StepEvidence, StepPlan, StepProposal, StepSources, approval, evidence,
        link_evidence, linkable, propose, request_id, step_taken,
    },
};
use harw_protocol::uia::{
    AssistantBlockedReason as Blocked, AssistantCooperationChange as Change, AssistantGroupContent,
    AssistantGroupGoal, AssistantInstanceRef, AssistantProposalGrant, AssistantStepEvidence,
    AssistantStepProposal, CoordinatorRef,
};
use harw_session_host::{HostError, record::RecordStore, uia_catalog::PersonalUiaRecord};
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    TeamSelection, check_plan_step,
    groups::{
        Asked, Book, Decision, Locked, Owner, Rows, Team, advance, assignment, busy, confirmed,
        digest, host_error, invalid, limit_left, message, open_target, print, project_root,
        requested,
    },
    plan_location, with_team_epoch, work_group,
};
use crate::{cli::GlobalArgs, personal_uia_provision::INVALID_CONFIRMATION};

const MAX_PROPOSALS: usize = 64;
const MAX_LINKS: usize = 256;
/// Results that one change links.
const MAX_BATCH: usize = 64;

const ARCHIVED: &str = "The team is archived.";
const NO_GOAL: &str = "The goal of the team is not a plan.";
const UNREADABLE: &str = "The plan of the team cannot be read. Its project must be trusted and have a durable plan of this owner.";
const NOT_OPEN: &str = "The plan is archived or not confirmed yet.";
const NOT_ACTIVE: &str =
    "The plan is not the active plan of its project, so no result can be linked to it.";
const OLD_GOAL: &str =
    "The goal of the team names another plan revision. Update the team to the present one first.";
const DEADLINE: &str = "The deadline of the team has passed.";
const MEMBERS: &str =
    "Every member must be a current assistant of this profile, and the coordinator must be active.";
const NO_STEP: &str = "There is no step to propose. A step must be ready, unassigned and read-only, no other work may have taken it, and the team needs another active member and an open budget.";
const OPEN_WORK: &str = "Work on this plan revision is running or can still start. Linking would end it. Wait for it or stop it first.";
const NO_RESULT: &str = "There is no finished result to link for this plan revision.";
const NO_GRANT: &str = "No grant covers this step. Create one with `grant`, or on an owner device that manages the team, and propose the steps again. A proposal never creates a grant.";
const NO_PROPOSAL: &str = "There is no such proposal of this team at this revision, or the team or its plan changed since. Propose the steps again.";
const NOT_APPROVABLE: &str = "The step cannot be approved. Its grant must be current and unused, its budget and deadline must be open, and no other work may have taken it.";

#[derive(Args, Debug)]
pub(super) struct PlanArgs {
    /// Any current assistant of the owner. Needed only if there are several.
    #[arg(long)]
    instance: Option<String>,
    #[command(subcommand)]
    command: PlanCommand,
}

#[derive(Subcommand, Debug)]
enum PlanCommand {
    /// Show the proposed steps and the finished results of a team.
    Show {
        #[arg(long)]
        id: String,
    },
    /// Suggest a member for every ready step. Without a confirmation this only
    /// shows the proposals. They grant and start nothing.
    Propose {
        #[arg(long)]
        id: String,
        /// Plan revision that the proposals are based on.
        #[arg(long)]
        revision: NonZeroU64,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Approve one proposed step under its existing grant and start the work.
    /// Run this in the project of the plan, like `contribute`.
    Approve {
        #[arg(long)]
        id: String,
        #[arg(long)]
        step: String,
        /// Revision of the proposal.
        #[arg(long)]
        revision: NonZeroU64,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Attach all finished results of a plan revision to their steps. This
    /// raises the plan revision and ends its open grants.
    Link {
        #[arg(long)]
        id: String,
        /// Plan revision that the results belong to.
        #[arg(long)]
        revision: NonZeroU64,
        #[arg(long)]
        confirm: Option<String>,
    },
}

/// One proposal of a team. The newest one of a step replaces the earlier one.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredProposal {
    pub(super) team: String,
    /// Team revision at which it was made.
    pub(super) team_revision: NonZeroU64,
    pub(super) project: String,
    pub(super) proposal: StepProposal,
}

impl StoredProposal {
    fn same_step(&self, other: &Self) -> bool {
        self.team == other.team
            && self.project == other.project
            && self.proposal.plan == other.proposal.plan
            && self.proposal.step == other.proposal.step
    }
}

/// What a linked result was made from. It only explains an existing link, so
/// one without a link is harmless.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LinkRecord {
    project: String,
    plan: PlanId,
    step: TaskId,
    work: WorkId,
    result: ContentDigest,
    sources: StepSources,
}

/// The rules of the stored proposals and links, as a part of the whole book.
pub(super) fn valid(book: &Book) -> bool {
    book.proposals.len() <= MAX_PROPOSALS
        && book.proposals.iter().enumerate().all(|(index, row)| {
            book.team(&row.team)
                .is_some_and(|team| row.team_revision <= team.revision)
                && !book.proposals[..index]
                    .iter()
                    .any(|other| other.same_step(row))
        })
        && book.links.len() <= MAX_LINKS
        && book.links.iter().enumerate().all(|(index, row)| {
            !book.links[..index]
                .iter()
                .any(|other| other.work == row.work)
        })
}

/// Project, plan and plan revision that a team works on.
pub(super) fn plan_goal(content: &AssistantGroupContent) -> Option<(&str, &str, u64)> {
    match &content.goal {
        AssistantGroupGoal::Plan {
            project,
            plan,
            revision,
        } => Some((project, plan, *revision)),
        AssistantGroupGoal::Text { .. } => None,
    }
}

/// Whether the proposal still belongs to the team as it is. A new coordinator,
/// another goal and a removed participant void it.
fn holds(team: &Team, stored: &StoredProposal) -> bool {
    let proposal = &stored.proposal;
    let goal = Some((
        stored.project.as_str(),
        proposal.plan.as_str(),
        proposal.plan_revision.value(),
    ));
    !team.archived
        && stored.team == team.id
        && stored.team_revision >= team.coordinator_since
        && plan_goal(&team.content) == goal
        && proposal.participant != team.content.coordinator
        && team
            .content
            .members
            .iter()
            .any(|member| member.instance == proposal.participant)
}

fn stored_id(book: &Book, stored: &StoredProposal) -> Result<String, HostError> {
    request_id(&book.owner, &stored.team, &stored.project, &stored.proposal).map_err(|_| invalid())
}

/// The contribution that this approval became.
fn submitted<'a>(
    views: &'a [TeamLedgerView],
    team: &str,
    request_id: &str,
) -> Option<&'a TeamContributionRow> {
    views
        .iter()
        .filter(|view| view.team_id == team)
        .flat_map(|view| &view.contributions)
        .find(|row| {
            let work = row.receipt.request.work.as_ref();
            work.is_some_and(|spec| spec.request_id == request_id)
        })
}

/// Whether a request is exactly the approval of a proposal that still holds.
/// The plan itself and the grant are checked by the caller.
pub(super) fn approvable(book: &Book, views: &[TeamLedgerView], change: &Change) -> bool {
    let Change::RequestContribution {
        request_id, group, ..
    } = change
    else {
        return false;
    };
    let Some(team) = book.team(group) else {
        return false;
    };
    book.proposals.iter().any(|stored| {
        let proposal = &stored.proposal;
        holds(team, stored)
            && stored_id(book, stored).is_ok_and(|id| id == *request_id)
            && approval(group, request_id, proposal).as_ref() == Some(change)
            && !step_taken(
                views,
                &stored.project,
                &proposal.plan,
                proposal.plan_revision,
                &proposal.step,
                Some(request_id),
            )
    })
}

/// How many open proposals a group change voids. They stay stored.
pub(super) fn invalidated(book: &Book, rows: &Rows, change: &Change) -> u16 {
    let (Change::UpdateGroup { id, .. }
    | Change::ReassignCoordinator { id, .. }
    | Change::ArchiveGroup { id, .. }) = change
    else {
        return 0;
    };
    let mut after = book.clone();
    if advance(&mut after, change).is_err() {
        return 0;
    }
    let (Some(before), Some(after)) = (book.team(id), after.team(id)) else {
        return 0;
    };
    let open = |stored: &StoredProposal| {
        rows.proposals.iter().any(|row| {
            row.group == stored.team
                && row.project == stored.project
                && row.plan == stored.proposal.plan.as_str()
                && row.step == stored.proposal.step.as_str()
                && row.contribution.is_none()
                && row.stale != Some(true)
        })
    };
    let voided = book
        .proposals
        .iter()
        .filter(|stored| holds(before, stored) && !holds(after, stored) && open(stored));
    u16::try_from(voided.count()).unwrap_or(u16::MAX)
}

/// None if it cannot be read. Being in use by others is no such answer.
fn readable<T>(found: PlanResult<T>) -> Result<Option<T>, HostError> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(PlanError::StoreContended) => Err(busy()),
        Err(_) => Ok(None),
    }
}

/// The plans of a trusted project. Fails only while others use them.
fn open_store(owner: &Owner<'_>, project: &str) -> Result<Option<FilePlanStore>, HostError> {
    let location = project_root(owner.home, project)
        .and_then(|root| plan_location(owner.home, owner.profile, &root, project).ok());
    match location {
        Some((path, config)) => readable(FilePlanStore::with_config(&path, config)),
        None => Ok(None),
    }
}

/// Add the proposals and the evidence to the rows of one state. A plan that
/// cannot be read leaves its rows unknown. One that is only in use also marks
/// all rows as contended, so that urgent changes such as a revocation do not
/// have to wait for it.
pub(super) fn fill(
    owner: &Owner<'_>,
    book: &Book,
    views: &[TeamLedgerView],
    now: Timestamp,
    rows: &mut Rows,
) -> Result<(), HostError> {
    let mut stores = BTreeMap::new();
    let mut contended = false;
    let mut read = |project: &str, plan: &str| {
        let id = PlanId::parse(plan).ok()?;
        let store = stores
            .entry(project.to_owned())
            .or_insert_with(|| open_store(owner, project));
        let found = match store {
            Ok(Some(store)) => readable(store.plan_by_id(&id)),
            Ok(None) => Ok(None),
            Err(_) => Err(busy()),
        };
        contended |= found.is_err();
        found
            .ok()
            .flatten()
            .filter(|plan| plan.tenant.as_ref() == Some(&owner.scope.tenant))
    };
    list(book, views, now, &mut read, rows)?;
    rows.contended = contended;
    Ok(())
}

/// `read` is called once for each plan.
fn list(
    book: &Book,
    views: &[TeamLedgerView],
    now: Timestamp,
    read: &mut dyn FnMut(&str, &str) -> Option<Plan>,
    rows: &mut Rows,
) -> Result<(), HostError> {
    let key = |project: &str, plan: &str| (project.to_owned(), plan.to_owned());
    let mut named = BTreeSet::new();
    for team in &book.groups {
        if let Some((project, plan, _)) = plan_goal(&team.content) {
            named.insert(key(project, plan));
        }
    }
    for stored in &book.proposals {
        named.insert(key(&stored.project, stored.proposal.plan.as_str()));
    }
    let finished = || {
        // Answers under a permission to ask or a grant without a step are no
        // evidence for a plan.
        let teams = views.iter().filter(|view| {
            asking_group(&view.team_id).is_none() && work_group(&view.team_id).is_none()
        });
        teams.flat_map(|view| {
            view.contributions
                .iter()
                .filter(|row| matches!(row.receipt.status, ContributionStatus::Verified { .. }))
                .map(move |row| (view.team_id.as_str(), row))
        })
    };
    for (_, row) in finished() {
        let request = &row.receipt.request;
        named.insert(key(&request.project, request.plan_id.as_str()));
    }
    let mut plans = BTreeMap::new();
    for (project, plan) in named {
        if let Some(found) = read(&project, &plan) {
            plans.insert((project, plan), found);
        }
    }
    for team in &book.groups {
        let goal = plan_goal(&team.content);
        if let Some(plan) = goal.and_then(|(project, plan, _)| plans.get(&key(project, plan))) {
            rows.plan_revisions
                .insert(team.id.clone(), plan.revision.value());
        }
    }
    for stored in &book.proposals {
        let team = book.team(&stored.team).ok_or_else(invalid)?;
        let plan = plans.get(&key(&stored.project, stored.proposal.plan.as_str()));
        rows.proposals
            .push(proposal_row(book, team, stored, views, plan, now)?);
    }
    rows.proposals.sort_by_cached_key(|row| {
        let open = row.contribution.is_none() && row.stale == Some(false);
        (
            !open,
            row.group.clone(),
            row.step.clone(),
            row.project.clone(),
            row.plan.clone(),
        )
    });
    for (team, row) in finished() {
        let request = &row.receipt.request;
        let plan = plans.get(&key(&request.project, request.plan_id.as_str()));
        let Some(found) = evidence(plan, row, recorded(book, row)) else {
            continue;
        };
        rows.evidence.push(AssistantStepEvidence {
            group: book.team(team).map(|team| team.id.clone()),
            contribution: row.id.to_string(),
            work: found.work,
            project: request.project.clone(),
            plan: request.plan_id.as_str().to_owned(),
            plan_revision: found.source_revisions.plan_revision.value(),
            step: found.step.as_str().to_owned(),
            result: found.result_digest,
            source: found.source_revisions.content,
            linked: found.linked,
            stale: found.stale,
        });
    }
    // Results that still need the owner come first.
    rows.evidence.sort_by_cached_key(|row| {
        (
            row.linked == Some(true),
            row.stale == Some(true),
            row.project.clone(),
            row.plan.clone(),
            row.step.clone(),
            row.contribution.clone(),
        )
    });
    Ok(())
}

fn proposal_row(
    book: &Book,
    team: &Team,
    stored: &StoredProposal,
    views: &[TeamLedgerView],
    plan: Option<&Plan>,
    now: Timestamp,
) -> Result<AssistantStepProposal, HostError> {
    let proposal = &stored.proposal;
    let request_id = stored_id(book, stored)?;
    let stale = if holds(team, stored) {
        plan.map(|plan| plan.revision != proposal.plan_revision)
    } else {
        Some(true)
    };
    let contribution = submitted(views, &stored.team, &request_id).map(|row| row.id.to_string());
    let open = contribution.is_none() && stale == Some(false);
    let blocked = open.then(|| blocked(book, team, stored, &request_id, views, now));
    Ok(AssistantStepProposal {
        group: stored.team.clone(),
        project: stored.project.clone(),
        plan: proposal.plan.as_str().to_owned(),
        plan_revision: proposal.plan_revision.value(),
        step: proposal.step.as_str().to_owned(),
        revision: proposal.revision,
        request_id,
        participant: proposal.participant.clone(),
        kind: proposal.kind,
        spec: proposal.spec.clone(),
        grant: proposal.grant.as_ref().map(|grant| AssistantProposalGrant {
            id: grant.id.to_string(),
            revision: grant.revision,
        }),
        contribution,
        blocked,
        stale,
    })
}

/// Why an open proposal has not become work yet.
fn blocked(
    book: &Book,
    team: &Team,
    stored: &StoredProposal,
    request_id: &str,
    views: &[TeamLedgerView],
    now: Timestamp,
) -> Blocked {
    let proposal = &stored.proposal;
    let view = views.iter().find(|view| view.team_id == stored.team);
    let named = view.zip(proposal.grant.as_ref()).and_then(|(view, named)| {
        let row = view.grants.iter().find(|row| row.id == named.id)?;
        Some((view, named, &row.grant))
    });
    let Some((view, named, grant)) = named else {
        return Blocked::GrantMissing;
    };
    if grant.revoked {
        return Blocked::GrantRevoked;
    }
    // Other work may have used the grant up meanwhile.
    let unused = contribution_handle(grant)
        .is_ok_and(|handle| !view.contributions.iter().any(|row| row.id == handle));
    let work = approval(&stored.team, request_id, proposal)
        .and_then(|change| assignment(grant, &change))
        .and_then(|request| request.work)
        .filter(|_| unused && grant.revision == named.revision);
    let Some(work) = work else {
        return Blocked::GrantMissing;
    };
    if grant.expires_at <= now {
        Blocked::GrantExpired
    } else if work.deadline <= now || team.content.deadline <= now {
        Blocked::DeadlinePassed
    } else if !limit_left(team, book, views, &view.team_id).admits(&view.contributions, &work) {
        Blocked::BudgetExhausted
    } else if step_taken(
        views,
        &stored.project,
        &proposal.plan,
        proposal.plan_revision,
        &proposal.step,
        Some(request_id),
    ) {
        // Other work has the step, so its grant does not cover it any more and
        // `approvable` refuses it.
        Blocked::GrantMissing
    } else {
        Blocked::AwaitingApproval
    }
}

/// The sources that were recorded when this exact result was linked.
fn recorded<'a>(book: &'a Book, row: &TeamContributionRow) -> Option<&'a StepSources> {
    let ContributionStatus::Verified { evidence } = row.receipt.status else {
        return None;
    };
    let request = &row.receipt.request;
    book.links
        .iter()
        .find(|link| {
            row.work.as_ref() == Some(&link.work)
                && link.project == request.project
                && link.plan == request.plan_id
                && link.step == request.step
                && link.result == evidence.digest
        })
        .map(|link| &link.sources)
}

/// A decided change of the shared plan, before anything is written.
pub(super) enum Planned {
    /// With the reason for the local owner.
    Settled(Decision, &'static str),
    Steps(Steps),
    Links(Box<Links>),
}

pub(super) struct Steps {
    project: String,
    drafted: Drafted,
    /// The coordinator and all active members.
    records: Vec<PersonalUiaRecord>,
}

pub(super) struct Links {
    store: FilePlanStore,
    project: String,
    plan: PlanId,
    revision: RevisionId,
    rows: Vec<StepEvidence>,
}

fn protected(reason: &'static str) -> Result<Planned, HostError> {
    Ok(Planned::Settled(Decision::Protected, reason))
}

/// Decide a change of the shared plan and collect what it would write.
fn prepare(
    owner: &Owner<'_>,
    book: &Book,
    change: &Change,
    now: Timestamp,
) -> Result<Planned, HostError> {
    let (group, expected, linking) = match change {
        Change::ProposeSteps {
            group,
            plan_revision,
        } => (group, *plan_revision, false),
        Change::LinkEvidence {
            group,
            plan_revision,
        } => (group, *plan_revision, true),
        _ => return Err(HostError::Revoked),
    };
    let Some(team) = book.team(group) else {
        return Ok(Planned::Settled(Decision::Conflict(None), ""));
    };
    if team.archived {
        return protected(ARCHIVED);
    }
    let Some((project, plan, goal_revision)) = plan_goal(&team.content) else {
        return protected(NO_GOAL);
    };
    let (Ok(id), Some(store)) = (PlanId::parse(plan), open_store(owner, project)?) else {
        return protected(UNREADABLE);
    };
    let found = store
        .plan_by_id(&id)
        .and_then(|plan| Ok((plan, store.plan_meta(&id)?)));
    let (plan, meta) = match found {
        Ok(found) => found,
        Err(PlanError::StoreContended) => return Err(busy()),
        Err(_) => return protected(UNREADABLE),
    };
    if plan.tenant.as_ref() != Some(&owner.scope.tenant) {
        return protected(UNREADABLE);
    }
    if plan.revision.value() != expected {
        let revision = Some(plan.revision.value());
        return Ok(Planned::Settled(Decision::Conflict(revision), ""));
    }
    if meta.archived || meta.approval == PlanApproval::Proposed {
        return protected(NOT_OPEN);
    }
    let views = owner.views(now)?;
    if linking {
        // Only the active plan can be written, and it is never switched here.
        match store.current() {
            Ok(active) if active.id == plan.id => {}
            Err(PlanError::StoreContended) => return Err(busy()),
            _ => return protected(NOT_ACTIVE),
        }
        return Ok(match results(book, &views, project, &plan, now) {
            Ok(rows) => Planned::Links(Box::new(Links {
                store,
                project: project.to_owned(),
                plan: plan.id,
                revision: plan.revision,
                rows,
            })),
            Err(reason) => Planned::Settled(Decision::Protected, reason),
        });
    }
    if goal_revision != expected {
        return protected(OLD_GOAL);
    }
    if team.content.deadline <= now {
        return protected(DEADLINE);
    }
    let Some(records) = owner.members(&team.content)? else {
        return protected(MEMBERS);
    };
    let mut coordinator = None;
    let mut members = Vec::new();
    let mut active = Vec::new();
    // The records have the order of the members.
    for (record, member) in records.into_iter().zip(&team.content.members) {
        if !record.is_active() {
            continue;
        }
        let peer = peer(owner, &record);
        if member.instance == team.content.coordinator {
            coordinator = Some(peer);
        } else {
            members.push((peer, member.role));
        }
        active.push(record);
    }
    let Some(coordinator) = coordinator else {
        return protected(MEMBERS);
    };
    let ready = ready_steps(book, &views, project, &plan, &coordinator);
    let drafted = propose(&StepPlan {
        plan: &plan,
        project,
        ready: &ready,
        ledger: views.iter().find(|view| view.team_id == team.id),
        coordinator: &coordinator,
        members: &members,
        limit: limit_left(team, book, &views, &team.id),
        now,
    })
    .map_err(host_error)?;
    if drafted.proposals.is_empty() {
        return protected(NO_STEP);
    }
    Ok(Planned::Steps(Steps {
        project: project.to_owned(),
        drafted,
        records: active,
    }))
}

/// The one plan step that a grant names.
pub(super) struct Place {
    pub(super) project: String,
    pub(super) plan: PlanId,
    pub(super) revision: RevisionId,
    pub(super) step: TaskId,
}

/// A step of the group's plan for a new grant. None unless the goal of the
/// group is exactly the present revision of an open plan of this owner that
/// has such a step. The step does not have to be ready, because a grant starts
/// nothing.
pub(super) fn grant_step(
    owner: &Owner<'_>,
    team: &Team,
    step: &str,
    (issuer, recipient): (&TeamPeer, &TeamPeer),
) -> Result<Option<Place>, HostError> {
    let Some((project, plan, revision)) = plan_goal(&team.content) else {
        return Ok(None);
    };
    let (Ok(id), Some(store)) = (PlanId::parse(plan), open_store(owner, project)?) else {
        return Ok(None);
    };
    let (Some(plan), Some(meta)) = (
        readable(store.plan_by_id(&id))?,
        readable(store.plan_meta(&id))?,
    ) else {
        return Ok(None);
    };
    let selection = TeamSelection {
        issuer: issuer.clone(),
        recipient: recipient.clone(),
        project: project.to_owned(),
        plan: id,
        revision: plan.revision,
        step: TaskId::new(step),
    };
    let open = !meta.archived
        && meta.approval != PlanApproval::Proposed
        && plan.revision.value() == revision
        && check_plan_step(&plan, &selection, false).is_ok();
    Ok(open.then_some(Place {
        project: selection.project,
        plan: selection.plan,
        revision: selection.revision,
        step: selection.step,
    }))
}

fn peer(owner: &Owner<'_>, record: &PersonalUiaRecord) -> TeamPeer {
    peer_at(owner.epoch, record)
}

/// The assistant as a grant of this epoch names it.
pub(super) fn peer_at(epoch: NonZeroU64, record: &PersonalUiaRecord) -> TeamPeer {
    TeamPeer {
        instance: AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
                epoch,
            },
        },
        config_revision: record.config_revision,
    }
}

/// The steps that nobody works on, has worked on or may have worked on.
fn ready_steps<'a>(
    book: &Book,
    views: &[TeamLedgerView],
    project: &str,
    plan: &'a Plan,
    coordinator: &TeamPeer,
) -> Vec<&'a PlanNode> {
    let proven = |step: &TaskId| {
        views
            .iter()
            .flat_map(|view| &view.contributions)
            .filter(|row| {
                let request = &row.receipt.request;
                request.project == project && request.plan_id == plan.id && request.step == *step
            })
            .filter_map(|row| evidence(Some(plan), row, recorded(book, row)))
            .any(|found| found.linked == Some(true) && found.stale == Some(false))
    };
    work_driver_team_ready_nodes(plan)
        .into_iter()
        .filter(|node| {
            // The same check as for the work itself, which needs one peer only
            // for the tenant.
            let selection = TeamSelection {
                issuer: coordinator.clone(),
                recipient: coordinator.clone(),
                project: project.to_owned(),
                plan: plan.id.clone(),
                revision: plan.revision,
                step: node.id.clone(),
            };
            check_plan_step(plan, &selection, true).is_ok()
                && !step_taken(views, project, &plan.id, plan.revision, &node.id, None)
                && !proven(&node.id)
        })
        .collect()
}

/// The finished results of this plan revision in the ledgers of all teams, or
/// why they cannot be linked now.
fn results(
    book: &Book,
    views: &[TeamLedgerView],
    project: &str,
    plan: &Plan,
    now: Timestamp,
) -> Result<Vec<StepEvidence>, &'static str> {
    let rows: Vec<&TeamContributionRow> = views
        .iter()
        .flat_map(|view| &view.contributions)
        .filter(|row| {
            let request = &row.receipt.request;
            request.project == project
                && request.plan_id == plan.id
                && request.plan_revision == plan.revision
        })
        .collect();
    let open = |row: &&TeamContributionRow| match row.receipt.status {
        ContributionStatus::Admitted => {
            let work = row.receipt.request.work.as_ref();
            row.approval == ContributionApproval::Current
                && work.is_none_or(|spec| spec.deadline > now)
        }
        ContributionStatus::Pending => row.running,
        _ => false,
    };
    if rows.iter().any(open) {
        return Err(OPEN_WORK);
    }
    let found: Vec<StepEvidence> = rows
        .into_iter()
        .filter(|row| row.approval != ContributionApproval::PlanChanged)
        .filter_map(|row| evidence(Some(plan), row, recorded(book, row)))
        .filter(|found| linkable(plan, found))
        .take(MAX_BATCH)
        .collect();
    if found.is_empty() {
        Err(NO_RESULT)
    } else {
        Ok(found)
    }
}

/// Decide a change of a device. The caller checked who may ask for it.
pub(super) fn decide(
    owner: &Owner<'_>,
    book: &Book,
    change: &Change,
    now: Timestamp,
) -> Result<Decision, HostError> {
    Ok(match prepare(owner, book, change, now)? {
        Planned::Settled(decision, _) => decision,
        Planned::Steps(_) | Planned::Links(_) => Decision::Ready,
    })
}

/// Prepare the change again under the lock of the teams and write it. False if
/// the plan changed in the meantime and nothing was written to it.
pub(super) fn write(
    owner: &Owner<'_>,
    locked: &mut Locked<'_>,
    change: &Change,
    device: &DeviceId,
    now: Timestamp,
    live: &dyn Fn() -> bool,
) -> Result<bool, HostError> {
    let planned = prepare(owner, &locked.book, change, now)?;
    apply(owner, locked, change, planned, device, now, live)
}

fn apply(
    owner: &Owner<'_>,
    locked: &mut Locked<'_>,
    change: &Change,
    planned: Planned,
    device: &DeviceId,
    now: Timestamp,
    live: &dyn Fn() -> bool,
) -> Result<bool, HostError> {
    match (planned, change) {
        (Planned::Settled(Decision::Conflict(_), _), _) => Ok(false),
        (Planned::Steps(steps), Change::ProposeSteps { group, .. }) => {
            save_steps(owner, locked, group, steps, now, live)?;
            Ok(true)
        }
        (Planned::Links(links), Change::LinkEvidence { .. }) => {
            save_links(owner, locked, &links, device, now, live)
        }
        _ => Err(HostError::Revoked),
    }
}

/// Save the proposals while the assistants they name stay as they are.
fn save_steps(
    owner: &Owner<'_>,
    locked: &mut Locked<'_>,
    group: &str,
    steps: Steps,
    now: Timestamp,
    live: &dyn Fn() -> bool,
) -> Result<(), HostError> {
    let mut book = locked.book.clone();
    if !merge(&mut book, group, &steps.project, steps.drafted.proposals)? {
        return Ok(());
    }
    if book.proposals.len() > MAX_PROPOSALS {
        discard(&mut book, &owner.views(now)?);
        if book.proposals.len() > MAX_PROPOSALS {
            return Err(HostError::Busy(
                "Too many proposals are open. Archive a team or approve some first.".into(),
            ));
        }
    }
    let records: Vec<&PersonalUiaRecord> = steps.records.iter().collect();
    owner
        .catalog()?
        .with_exact_records(&records, || locked.save(&book, live))?;
    locked.book = book;
    Ok(())
}

/// Replace the proposals of these steps. An unchanged one keeps its revision,
/// so that an approval of it stays the same request. False if nothing changed.
fn merge(
    book: &mut Book,
    group: &str,
    project: &str,
    proposals: Vec<StepProposal>,
) -> Result<bool, HostError> {
    let team = book.team(group).ok_or(HostError::Revoked)?;
    let (team_revision, term) = (team.revision, team.coordinator_since);
    let mut changed = false;
    for proposal in proposals {
        let mut next = StoredProposal {
            team: group.to_owned(),
            team_revision,
            project: project.to_owned(),
            proposal,
        };
        let earlier = book.proposals.iter_mut().find(|row| row.same_step(&next));
        let Some(row) = earlier else {
            book.proposals.push(next);
            changed = true;
            continue;
        };
        next.proposal.revision = row.proposal.revision;
        if next.proposal != row.proposal {
            next.proposal.revision = next.proposal.revision.checked_add(1).ok_or_else(invalid)?;
        } else if row.team_revision >= term {
            continue;
        }
        *row = next;
        changed = true;
    }
    Ok(changed)
}

/// Drop the proposals that can no longer be approved.
fn discard(book: &mut Book, views: &[TeamLedgerView]) {
    let kept: Vec<StoredProposal> = book
        .proposals
        .iter()
        .filter(|stored| {
            book.team(&stored.team)
                .is_some_and(|team| holds(team, stored))
                && stored_id(book, stored)
                    .is_ok_and(|id| submitted(views, &stored.team, &id).is_none())
        })
        .cloned()
        .collect();
    book.proposals = kept;
}

/// Record the sources first and link afterwards. A record without a link says
/// nothing, but a link without its record would count as stale for good.
fn save_links(
    owner: &Owner<'_>,
    locked: &mut Locked<'_>,
    links: &Links,
    device: &DeviceId,
    now: Timestamp,
    live: &dyn Fn() -> bool,
) -> Result<bool, HostError> {
    let mut book = locked.book.clone();
    for row in &links.rows {
        book.links.retain(|link| link.work != row.work);
        book.links.push(LinkRecord {
            project: links.project.clone(),
            plan: links.plan.clone(),
            step: row.step.clone(),
            work: row.work.clone(),
            result: row.result_digest,
            sources: row.source_revisions.clone(),
        });
    }
    if book.links.len() > MAX_LINKS {
        // A record of work that no ledger knows any more explains nothing.
        let views = owner.views(now)?;
        book.links.retain(|link| {
            let mut rows = views.iter().flat_map(|view| &view.contributions);
            rows.any(|row| row.work.as_ref() == Some(&link.work))
        });
        if book.links.len() > MAX_LINKS {
            return Err(HostError::Busy("Too many results are linked.".into()));
        }
    }
    if book.links != locked.book.links {
        locked.save(&book, live)?;
        locked.book = book;
    }
    // The plan names the change of the owner, but not the device itself.
    let actor = digest(&("harw.team.plan.actor/v1", owner.scope, device))?;
    let linked = link_evidence(
        &links.store,
        &links.plan,
        links.revision,
        &links.rows,
        &format!("owner-device:{actor}"),
        now,
        live,
    );
    match linked {
        Ok(_) => Ok(true),
        Err(
            PlanError::RevisionConflict { .. }
            | PlanError::PlanNotFound
            | PlanError::PlanUnknown { .. },
        ) => Ok(false),
        Err(PlanError::StoreContended) if live() => Err(busy()),
        Err(PlanError::StoreContended) => Err(HostError::Revoked),
        // The write may have happened, so it is never repeated here.
        Err(_) => Err(HostError::Storage(
            "The state of the plan is unclear. Read it again before linking.".into(),
        )),
    }
}

/// Without a confirmation everything only shows its exact content. An approved
/// step is returned as the request that the caller submits like any other.
pub(super) fn execute(
    global: &GlobalArgs,
    home: &Path,
    profile: &str,
    device: &DeviceId,
    args: PlanArgs,
) -> Result<Option<ContributionRequest>, String> {
    let command = args.command;
    let change = match &command {
        PlanCommand::Propose { id, revision, .. } => Some(Change::ProposeSteps {
            group: id.clone(),
            plan_revision: revision.get(),
        }),
        PlanCommand::Link { id, revision, .. } => Some(Change::LinkEvidence {
            group: id.clone(),
            plan_revision: revision.get(),
        }),
        PlanCommand::Show { .. } | PlanCommand::Approve { .. } => None,
    };
    if change.as_ref().is_some_and(|row| row.validate().is_err()) {
        return Err("The team name or the plan revision is invalid.".into());
    }
    let target = open_target(home, profile, device, args.instance.as_deref())?;
    let (output, request) = target
        .with_current_catalog(|_, record| {
            let records = RecordStore::new(&target.remote_dir().join("host"));
            let epoch = records.durable_epoch()?;
            with_team_epoch(target.remote_dir(), &records, epoch, false, || {
                let owner = Owner::local(home, &target, record, epoch)?;
                match (&command, &change) {
                    (PlanCommand::Show { id }, _) => Ok((show(&owner, id)?, None)),
                    (
                        PlanCommand::Approve {
                            id,
                            step,
                            revision,
                            confirm,
                        },
                        _,
                    ) => approve(&owner, id, step, *revision, confirm.as_deref()),
                    (
                        PlanCommand::Propose { confirm, .. } | PlanCommand::Link { confirm, .. },
                        Some(change),
                    ) => Ok((
                        write_local(&owner, change, device, confirm.as_deref())?,
                        None,
                    )),
                    _ => Err(HostError::Revoked),
                }
            })
        })
        .map_err(message)?;
    if request.is_none() {
        print(global, output)?;
    }
    Ok(request)
}

fn denied(text: &str) -> HostError {
    HostError::Denied(text.into())
}

fn no_team() -> HostError {
    denied("There is no team with this name.")
}

fn show(owner: &Owner<'_>, id: &str) -> Result<Value, HostError> {
    let book = owner.book()?;
    let team = book.team(id).ok_or_else(no_team)?;
    let rows = owner.rows(&book, Timestamp::now(), false)?;
    if rows.contended {
        return Err(busy());
    }
    let proposals: Vec<_> = rows
        .proposals
        .iter()
        .filter(|row| row.group == id)
        .collect();
    let evidence: Vec<_> = rows
        .evidence
        .iter()
        .filter(|row| row.group.as_deref() == Some(id))
        .collect();
    Ok(json!({
        "team": id,
        "goal": team.content.goal,
        // Null if the team has no plan or the plan cannot be read.
        "plan_revision": rows.plan_revisions.get(id),
        "proposals": proposals,
        "evidence": evidence,
        "rights_granted": false,
    }))
}

/// The exact content of a prepared change and the digest that confirms it.
fn reviewed(
    owner: &Owner<'_>,
    change: &Change,
    planned: &Planned,
) -> Result<(Value, ContentDigest), HostError> {
    let content = match planned {
        Planned::Settled(Decision::Conflict(Some(revision)), _) => {
            return Err(HostError::Denied(format!(
                "The plan is now at revision {revision}. Read it before changing it."
            )));
        }
        Planned::Settled(Decision::Conflict(None), _) => return Err(no_team()),
        Planned::Settled(_, reason) => return Err(denied(reason)),
        Planned::Steps(steps) => json!({
            "proposals": steps.drafted.proposals, "skipped": steps.drafted.skipped,
        }),
        Planned::Links(links) => json!({ "results": links.rows }),
    };
    let review = digest(&(
        "harw.team.plan.review/v1",
        owner.scope,
        owner.epoch,
        change,
        &content,
    ))?;
    Ok((content, review))
}

fn write_local(
    owner: &Owner<'_>,
    change: &Change,
    device: &DeviceId,
    confirm: Option<&str>,
) -> Result<Value, HostError> {
    let (directory, _) = owner.root(false)?.ok_or_else(no_team)?;
    let planned = prepare(owner, &owner.book()?, change, Timestamp::now())?;
    let (content, review) = reviewed(owner, change, &planned)?;
    if !confirmed(confirm, review)? {
        return Ok(json!({
            "state": "preview", "change": change, "content": content,
            "rights_granted": false, "confirmation": review,
        }));
    }
    let mut locked = Locked::open(&directory, owner.scope, true)?;
    let now = Timestamp::now();
    let planned = prepare(owner, &locked.book, change, now)?;
    if reviewed(owner, change, &planned)?.1 != review {
        return Err(denied(INVALID_CONFIRMATION));
    }
    if !apply(owner, &mut locked, change, planned, device, now, &|| true)? {
        return Err(denied(
            "The plan changed in the meantime. Read it before changing it.",
        ));
    }
    Ok(json!({
        "state": "applied", "change": change, "content": content, "rights_granted": false,
    }))
}

/// The request that approves one proposal, once the owner confirmed it. Its
/// grant, both assistants and the plan are checked again when it is submitted.
fn approve(
    owner: &Owner<'_>,
    id: &str,
    step: &str,
    revision: NonZeroU64,
    confirm: Option<&str>,
) -> Result<(Value, Option<ContributionRequest>), HostError> {
    let book = owner.book()?;
    let team = book.team(id).ok_or_else(no_team)?;
    let stored = book
        .proposals
        .iter()
        .find(|row| {
            holds(team, row)
                && row.proposal.step.as_str() == step
                && row.proposal.revision == revision
        })
        .ok_or_else(|| denied(NO_PROPOSAL))?;
    let request_id = stored_id(&book, stored)?;
    let change = approval(id, &request_id, &stored.proposal).ok_or_else(|| denied(NO_GRANT))?;
    let now = Timestamp::now();
    let views = owner.views(now)?;
    let request = match requested(&book, &views, &change, &team.content.coordinator, now) {
        Asked::Stored(request) => *request,
        Asked::Open(assignment) => assignment.request,
        Asked::Settled(Decision::Conflict(_)) => {
            return Err(denied(
                "The grant of this proposal changed, is gone or is used by other work. Propose the steps again.",
            ));
        }
        Asked::Settled(_) => return Err(denied(NOT_APPROVABLE)),
    };
    let review = digest(&(
        "harw.team.plan.review/v1",
        owner.scope,
        owner.epoch,
        &change,
        &stored.proposal,
    ))?;
    if confirmed(confirm, review)? {
        return Ok((Value::Null, Some(request)));
    }
    let output = json!({
        "state": "preview", "change": change, "proposal": stored.proposal,
        "rights_granted": false, "confirmation": review,
    });
    Ok((output, None))
}

#[cfg(test)]
mod tests {
    use harw_plan::{
        PlanNodeKind, PlanNodeStatus,
        testing::{base_node, base_plan},
    };
    use harw_plan_bridge::team_contribution::{ArtifactRead, ContributionReceipt, PeerReadGrant};
    use harw_protocol::uia::{AssistantGroupRole, AssistantInstanceId};

    use super::*;
    use crate::personal_uia_team::{
        groups::{
            self,
            tests::{
                TestResult, archive, at, content, grant_row, reassign, review_grant, revision,
                scope, settled, update, view,
            },
        },
        work_team,
    };

    /// The step `routes` of plan `p-1` at revision 4, as in the shared grants.
    fn plan() -> TestResult<Plan> {
        let mut plan = base_plan();
        plan.id = PlanId::parse("p-1")?;
        plan.revision = RevisionId::new(4);
        plan.tenant = Some(scope()?.tenant);
        plan.nodes = vec![PlanNode {
            kind: PlanNodeKind::Analysis,
            status: PlanNodeStatus::Ready,
            write_scope: Vec::new(),
            ..base_node("routes")
        }];
        Ok(plan)
    }

    fn planned_content(coordinator: &str) -> TestResult<AssistantGroupContent> {
        Ok(AssistantGroupContent {
            goal: AssistantGroupGoal::Plan {
                project: "trip".into(),
                plan: "p-1".into(),
                revision: 4,
            },
            ..content(coordinator)?
        })
    }

    /// The team `travel` with the plan as its goal, coordinated by `one`.
    fn book() -> TestResult<Book> {
        let mut book = Book::empty(&scope()?);
        let change = Change::CreateGroup {
            id: "travel".into(),
            content: Box::new(planned_content("one")?),
        };
        change.validate()?;
        advance(&mut book, &change)?;
        Ok(book)
    }

    fn ledger(
        grants: &[PeerReadGrant],
        contributions: Vec<TeamContributionRow>,
    ) -> TestResult<TeamLedgerView> {
        let grants = grants.iter().cloned().map(grant_row);
        Ok(view(
            "travel",
            grants.collect::<TestResult<_>>()?,
            contributions,
        ))
    }

    fn same(ledger: &TeamLedgerView) -> TeamLedgerView {
        view(
            &ledger.team_id,
            ledger.grants.clone(),
            ledger.contributions.clone(),
        )
    }

    fn drafted(book: &Book, view: &TeamLedgerView, plan: &Plan) -> TestResult<Vec<StepProposal>> {
        let granted = review_grant(1, 500)?;
        let views = std::slice::from_ref(view);
        let ready = ready_steps(book, views, "trip", plan, &granted.issuer);
        Ok(propose(&StepPlan {
            plan,
            project: "trip",
            ready: &ready,
            ledger: Some(view),
            coordinator: &granted.issuer,
            members: &[(granted.recipient.clone(), AssistantGroupRole::Reviewer)],
            limit: book.groups[0].limit(),
            now: at(10)?,
        })?
        .proposals)
    }

    /// A book with the one proposal that this ledger allows.
    fn proposed(view: &TeamLedgerView) -> TestResult<Book> {
        let mut book = book()?;
        let proposals = drafted(&book, view, &plan()?)?;
        assert_eq!(proposals.len(), 1);
        assert!(merge(&mut book, "travel", "trip", proposals)?);
        assert!(book.valid_for(&scope()?));
        Ok(book)
    }

    fn approval_of(book: &Book) -> TestResult<Change> {
        let stored = &book.proposals[0];
        let id = stored_id(book, stored)?;
        Ok(approval(&stored.team, &id, &stored.proposal).ok_or("approval")?)
    }

    /// The row that the approval creates under its grant.
    fn row(
        granted: &PeerReadGrant,
        change: &Change,
        status: ContributionStatus,
    ) -> TestResult<TeamContributionRow> {
        Ok(TeamContributionRow {
            id: contribution_handle(granted)?,
            revision: NonZeroU64::MIN,
            receipt: ContributionReceipt {
                request: assignment(granted, change).ok_or("assignment")?,
                intent: ContentDigest::of(b"intent"),
                reserved_bytes: 8,
                status,
            },
            approval: ContributionApproval::Current,
            work: Some(WorkId::try_from_str("work:1")?),
            running: false,
            updated_at: None,
            output: None,
            tokens: Some(0),
            wall_secs: Some(0),
            open_dependencies: false,
        })
    }

    fn rows(book: &Book, views: &[TeamLedgerView], plan: Option<&Plan>) -> TestResult<Rows> {
        let mut rows = Rows::default();
        list(book, views, at(100)?, &mut |_, _| plan.cloned(), &mut rows)?;
        Ok(rows)
    }

    fn verified() -> ContributionStatus {
        ContributionStatus::Verified {
            evidence: ArtifactRead {
                digest: ContentDigest::of(b"result"),
                bytes: 6,
            },
        }
    }

    #[test]
    fn a_proposal_without_a_grant_is_listed_but_cannot_be_approved() -> TestResult {
        let empty = ledger(&[], vec![])?;
        let book = proposed(&empty)?;
        assert!(book.proposals[0].proposal.grant.is_none());
        assert!(approval_of(&book).is_err());
        let listed = rows(&book, &[empty], Some(&plan()?))?;
        let [row] = listed.proposals.as_slice() else {
            return Err("one proposal".into());
        };
        assert_eq!(row.blocked, Some(Blocked::GrantMissing));
        assert_eq!((row.stale, row.approval().is_none()), (Some(false), true));

        // Naming a grant in the request does not help either.
        let granted = review_grant(1, 500)?;
        let with = proposed(&ledger(std::slice::from_ref(&granted), vec![])?)?;
        let change = approval_of(&with)?;
        assert!(approvable(&with, &[], &change) && !approvable(&book, &[], &change));
        assert_eq!(
            settled(&book, ledger(&[granted], vec![])?, &change)?,
            Decision::Protected
        );
        Ok(())
    }

    #[test]
    fn an_approval_fits_only_the_proposal_as_it_is_stored() -> TestResult {
        let granted = review_grant(1, 500)?;
        let listed = ledger(std::slice::from_ref(&granted), vec![])?;
        let book = proposed(&listed)?;
        let change = approval_of(&book)?;
        change.validate()?;
        assert_eq!(settled(&book, same(&listed), &change)?, Decision::Ready);

        let mut moved = planned_content("one")?;
        moved.goal = AssistantGroupGoal::Plan {
            project: "trip".into(),
            plan: "p-1".into(),
            revision: 5,
        };
        let mut alone = planned_content("one")?;
        alone
            .members
            .retain(|member| member.instance.as_str() == "one");
        for step in [
            reassign(1, "two")?,
            archive(1),
            update(1, moved),
            update(1, alone),
        ] {
            let mut other = book.clone();
            advance(&mut other, &step)?;
            assert!(!approvable(&other, &[], &change));
            // The proposal is void, but it is not lost.
            assert_eq!(other.proposals.len(), 1);
            assert_eq!(
                settled(&other, same(&listed), &change)?,
                Decision::Protected
            );
        }
        let mut renamed = planned_content("one")?;
        renamed.name = "Coast team".into();
        let mut other = book.clone();
        advance(&mut other, &update(1, renamed))?;
        assert!(approvable(&other, &[], &change));

        let mut revised = book.clone();
        revised.proposals[0].proposal.revision = revision(2)?;
        assert!(!approvable(&revised, &[], &change));
        let mut edited = change.clone();
        if let Change::RequestContribution { spec, .. } = &mut edited {
            spec.brief.push('.');
        }
        assert!(!approvable(&book, &[], &edited));
        assert_eq!(settled(&book, listed, &edited)?, Decision::Protected);
        Ok(())
    }

    #[test]
    fn an_approval_submits_once_and_unclear_work_blocks_its_step() -> TestResult {
        let granted = review_grant(1, 500)?;
        let spare = review_grant(2, 500)?;
        let book = proposed(&ledger(std::slice::from_ref(&granted), vec![])?)?;
        let change = approval_of(&book)?;
        for (status, revision, free) in [
            (ContributionStatus::Pending, 4, false),
            (ContributionStatus::Pending, 5, false),
            (ContributionStatus::Admitted, 4, false),
            (verified(), 4, false),
            (ContributionStatus::Cancelled { started: true }, 4, false),
            (ContributionStatus::Failed, 4, true),
        ] {
            let done = row(&granted, &change, status)?;
            let ledger = ledger(&[granted.clone(), spare.clone()], vec![done])?;
            // The same approval finds its own work.
            assert_eq!(settled(&book, same(&ledger), &change)?, Decision::Done);
            let mut present = plan()?;
            present.revision = RevisionId::new(revision);
            let views = [ledger];
            let ready = ready_steps(&book, &views, "trip", &present, &granted.issuer);
            assert_eq!(!ready.is_empty(), free);
        }

        // Another proposal for the step is blocked by the unclear work too.
        let mut later = book.clone();
        let mut proposal = later.proposals[0].proposal.clone();
        proposal.grant = Some(harw_plan_bridge::team_plan::ProposedGrant {
            id: grant_row(spare.clone())?.id,
            revision: spare.revision,
        });
        assert!(merge(&mut later, "travel", "trip", vec![proposal])?);
        let other = approval_of(&later)?;
        for (status, decision) in [
            (ContributionStatus::Pending, Decision::Protected),
            (
                ContributionStatus::Cancelled { started: false },
                Decision::Ready,
            ),
        ] {
            let done = row(&granted, &change, status)?;
            let ledger = ledger(&[granted.clone(), spare.clone()], vec![done])?;
            // The list offers an approval only if it would be accepted.
            let listed = rows(&later, &[same(&ledger)], Some(&plan()?))?;
            let offered = if decision == Decision::Ready {
                Blocked::AwaitingApproval
            } else {
                Blocked::GrantMissing
            };
            assert_eq!(listed.proposals[0].blocked, Some(offered));
            assert_eq!(settled(&later, ledger, &other)?, decision);
        }
        Ok(())
    }

    #[test]
    fn a_group_change_names_the_proposals_it_voids() -> TestResult {
        let granted = review_grant(1, 500)?;
        let listed = ledger(std::slice::from_ref(&granted), vec![])?;
        let book = proposed(&listed)?;
        let present = plan()?;
        let open = rows(&book, std::slice::from_ref(&listed), Some(&present))?;
        assert_eq!(open.proposals[0].blocked, Some(Blocked::AwaitingApproval));
        assert!(open.proposals[0].approval() == Some(approval_of(&book)?));
        assert_eq!(invalidated(&book, &open, &reassign(1, "two")?), 1);
        assert_eq!(invalidated(&book, &open, &archive(1)), 1);
        let same = update(1, planned_content("one")?);
        assert_eq!(invalidated(&book, &open, &same), 0);
        assert_eq!(invalidated(&book, &open, &approval_of(&book)?), 0);

        // A proposal that became work is not open any more.
        let done = row(&granted, &approval_of(&book)?, ContributionStatus::Admitted)?;
        let taken = rows(&book, &[ledger(&[granted], vec![done])?], Some(&present))?;
        assert!(taken.proposals[0].contribution.is_some());
        assert_eq!(taken.proposals[0].blocked, None);
        assert_eq!(invalidated(&book, &taken, &archive(1)), 0);
        Ok(())
    }

    #[test]
    fn an_unchanged_proposal_keeps_its_revision() -> TestResult {
        let granted = review_grant(1, 500)?;
        let listed = ledger(&[granted], vec![])?;
        let mut book = proposed(&listed)?;
        let first = approval_of(&book)?;
        let again = drafted(&book, &listed, &plan()?)?;
        assert!(!merge(&mut book, "travel", "trip", again.clone())?);
        assert!(approval_of(&book)? == first);

        let mut changed = again;
        changed[0].spec.brief.push('.');
        assert!(merge(&mut book, "travel", "trip", changed)?);
        assert_eq!(book.proposals.len(), 1);
        assert_eq!(book.proposals[0].proposal.revision.get(), 2);
        assert!(!approvable(&book, &[], &first));
        Ok(())
    }

    #[test]
    fn only_proposals_that_can_be_approved_survive_a_full_list() -> TestResult {
        let granted = review_grant(1, 500)?;
        let listed = ledger(std::slice::from_ref(&granted), vec![])?;
        let mut open = proposed(&listed)?;
        let change = approval_of(&open)?;
        discard(&mut open, &[listed]);
        assert_eq!(open.proposals.len(), 1);
        let mut submitted = open.clone();
        let done = row(&granted, &change, ContributionStatus::Failed)?;
        discard(&mut submitted, &[ledger(&[granted], vec![done])?]);
        assert!(submitted.proposals.is_empty());
        advance(&mut open, &archive(1))?;
        discard(&mut open, &[]);
        assert!(open.proposals.is_empty());
        Ok(())
    }

    #[test]
    fn results_wait_for_open_work_and_are_linked_with_their_sources() -> TestResult {
        let granted = review_grant(1, 500)?;
        let spare = review_grant(2, 500)?;
        let mut book = proposed(&ledger(std::slice::from_ref(&granted), vec![])?)?;
        let change = approval_of(&book)?;
        let plan = plan()?;
        let done = row(&granted, &change, verified())?;
        let with = |other: TeamContributionRow| -> TestResult<[TeamLedgerView; 1]> {
            Ok([ledger(&[], vec![done.clone(), other])?])
        };
        let mut other = row(&granted, &change, ContributionStatus::Admitted)?;
        other.id = contribution_handle(&spare)?;
        other.work = Some(WorkId::try_from_str("work:2")?);
        let now = at(10)?;
        let refused = |other: &TeamContributionRow, now| -> TestResult<Option<&'static str>> {
            Ok(results(&book, &with(other.clone())?, "trip", &plan, now).err())
        };
        assert_eq!(refused(&other, now)?, Some(OPEN_WORK));
        // It can no longer start after its deadline or without its grant.
        assert_eq!(refused(&other, at(500)?)?, None);
        other.approval = ContributionApproval::Revoked;
        assert_eq!(refused(&other, now)?, None);
        other.receipt.status = ContributionStatus::Pending;
        assert_eq!(refused(&other, now)?, None);
        other.running = true;
        assert_eq!(refused(&other, now)?, Some(OPEN_WORK));

        let views = [ledger(&[], vec![done])?];
        let found = results(&book, &views, "trip", &plan, now)?;
        assert_eq!(found.len(), 1);
        let mut later = plan.clone();
        later.revision = RevisionId::new(5);
        assert_eq!(
            results(&book, &views, "trip", &later, now).err(),
            Some(NO_RESULT)
        );

        // The record explains the link through later plan revisions.
        later.nodes[0].evidence.push(harw_plan::EvidenceRef {
            kind: harw_plan::EvidenceKind::Job,
            locator: "work:1".into(),
            attached_at: later.created_at,
            actor: "owner".into(),
            digest: Some(found[0].result_digest),
        });
        let state = |book: &Book| -> TestResult<(Option<bool>, Option<bool>)> {
            let rows = rows(book, &views, Some(&later))?;
            Ok((rows.evidence[0].linked, rows.evidence[0].stale))
        };
        assert_eq!(state(&book)?, (Some(true), Some(true)));
        book.links.push(LinkRecord {
            project: "trip".into(),
            plan: plan.id.clone(),
            step: found[0].step.clone(),
            work: found[0].work.clone(),
            result: found[0].result_digest,
            sources: found[0].source_revisions.clone(),
        });
        assert!(book.valid_for(&scope()?));
        assert_eq!(state(&book)?, (Some(true), Some(false)));
        // A proven step is not proposed again.
        let coordinator = &granted.issuer;
        assert!(ready_steps(&book, &views, "trip", &later, coordinator).is_empty());
        book.links.push(book.links[0].clone());
        assert!(!book.valid_for(&scope()?));
        Ok(())
    }

    #[test]
    fn work_without_a_step_is_no_evidence_for_a_plan() -> TestResult {
        let book = book()?;
        let mut granted = review_grant(1, 500)?;
        let change = groups::tests::ask(&granted, json!({}))?;
        let done = row(&granted, &change, verified())?;
        let named = [ledger(&[], vec![done])?];
        assert_eq!(rows(&book, &named, Some(&plan()?))?.evidence.len(), 1);
        granted.team_id = work_team(groups::group_digest(&scope()?, "travel")?, 0);
        let done = row(&granted, &change, verified())?;
        let reserved = [view(&granted.team_id, vec![], vec![done])];
        let mut read = Vec::new();
        let mut listed = Rows::default();
        list(
            &book,
            &reserved,
            at(100)?,
            &mut |project, plan| {
                read.push((project.to_owned(), plan.to_owned()));
                None
            },
            &mut listed,
        )?;
        assert!(listed.evidence.is_empty());
        // Only the goal of the team is looked up, never the reserved plan.
        assert_eq!(read, [("trip".to_owned(), "p-1".to_owned())]);
        Ok(())
    }

    #[test]
    fn an_unreadable_plan_leaves_everything_unknown() -> TestResult {
        let granted = review_grant(1, 500)?;
        let listed = ledger(std::slice::from_ref(&granted), vec![])?;
        let book = proposed(&listed)?;
        let done = row(&granted, &approval_of(&book)?, verified())?;
        let views = [ledger(&[granted], vec![done])?];
        let unknown = rows(&book, &[listed], None)?;
        assert_eq!(unknown.proposals[0].stale, None);
        assert_eq!(unknown.proposals[0].blocked, None);
        assert!(unknown.plan_revisions.is_empty());
        let unknown = rows(&book, &views, None)?;
        let found = &unknown.evidence[0];
        assert_eq!((found.linked, found.stale), (None, None));

        // Both sections are part of the one snapshot.
        let mut known = rows(&book, &views, Some(&plan()?))?;
        assert_eq!(known.plan_revisions.get("travel"), Some(&4));
        let snapshot = known.snapshot()?;
        assert_ne!(unknown.snapshot()?, snapshot);
        let proposals = std::mem::take(&mut known.proposals);
        assert_ne!(known.snapshot()?, snapshot);
        known.proposals = proposals;
        assert_eq!(known.snapshot()?, snapshot);
        known.evidence.clear();
        assert_ne!(known.snapshot()?, snapshot);
        Ok(())
    }

    #[test]
    fn a_plan_in_use_is_not_taken_for_an_unreadable_one() -> TestResult {
        assert!(matches!(readable(Ok(4)), Ok(Some(4))));
        assert!(matches!(
            readable::<Plan>(Err(PlanError::PlanNotFound)),
            Ok(None)
        ));
        assert!(matches!(
            readable::<Plan>(Err(PlanError::StoreContended)),
            Err(HostError::Busy(_))
        ));

        // Its rows never become the snapshot of a state.
        let book = proposed(&ledger(&[], vec![])?)?;
        let mut rows = rows(&book, &[], None)?;
        assert!(rows.snapshot().is_ok());
        rows.contended = true;
        assert!(matches!(rows.snapshot(), Err(HostError::Busy(_))));
        Ok(())
    }

    #[test]
    fn a_book_without_proposals_is_stored_as_before() -> TestResult {
        let earlier = json!(book()?);
        assert!(earlier.get("proposals").is_none() && earlier.get("links").is_none());
        let read: Book = serde_json::from_value(earlier)?;
        assert!(read.valid_for(&scope()?));
        assert!(read.proposals.is_empty() && read.links.is_empty());

        let mut book = proposed(&ledger(&[], vec![])?)?;
        let read: Book = serde_json::from_value(json!(book))?;
        assert!(read.proposals == book.proposals);
        book.proposals.push(book.proposals[0].clone());
        assert!(!book.valid_for(&scope()?));
        book.proposals[1].team = "other".into();
        assert!(!book.valid_for(&scope()?));
        book.proposals.pop();
        book.proposals[0].team_revision = revision(2)?;
        assert!(!book.valid_for(&scope()?));
        Ok(())
    }

    #[test]
    fn only_a_proposed_member_beside_the_coordinator_holds() -> TestResult {
        let book = proposed(&ledger(&[], vec![])?)?;
        let team = &book.groups[0];
        let mut stored = book.proposals[0].clone();
        assert!(holds(team, &stored));
        for participant in ["one", "three"] {
            stored.proposal.participant = AssistantInstanceId::parse(participant)?;
            assert!(!holds(team, &stored));
        }
        Ok(())
    }

    #[test]
    fn plan_commands_name_their_team_and_revision() -> TestResult {
        use clap::Parser as _;

        use crate::cli::Cli;

        let accepted = |rest: &[&str]| {
            let base = ["harw", "uia", "team", "--device", "phone", "plan"];
            Cli::try_parse_from(base.iter().chain(rest)).is_ok()
        };
        for command in [
            &["show", "--id", "travel"][..],
            &["--instance", "one", "show", "--id", "travel"],
            &["propose", "--id", "travel", "--revision", "4"],
            &[
                "propose",
                "--id",
                "travel",
                "--revision",
                "4",
                "--confirm",
                "ab",
            ],
            &[
                "approve",
                "--id",
                "travel",
                "--step",
                "routes",
                "--revision",
                "1",
            ],
            &["link", "--id", "travel", "--revision", "4"],
        ] {
            assert!(accepted(command), "{command:?}");
        }
        for command in [
            &["show"][..],
            &["propose", "--id", "travel"],
            &["propose", "--id", "travel", "--revision", "0"],
            &["approve", "--id", "travel", "--revision", "1"],
            &["approve", "--id", "travel", "--step", "routes"],
            &["link", "--revision", "4"],
        ] {
            assert!(!accepted(command), "{command:?}");
        }
        Ok(())
    }
}
