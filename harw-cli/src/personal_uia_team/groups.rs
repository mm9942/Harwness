//! Durable teams of the owner's own assistants. A team only describes
//! intended work. Membership grants no read, work or memory right. The
//! pairwise grants of the ledger stay authoritative and are only listed under
//! the team with exactly their name. Requests under a standing permission and
//! work without a plan step lie in reserved ledgers of their team, and count
//! against its limits as well.
//!
//! A device sees and changes teams only after a local release for exactly that
//! device and assistant. A device with the right to manage can request the
//! analysis or review that an existing grant describes, and only within the
//! limits of the grant and of the team. A task for several assistants is one
//! such request for each of them. Together they have to fit the same limits.
//!
//! Such a device can also create a grant for one use, if its release was
//! confirmed with this right. It names the assistant, the text, finished
//! results of the same team and the limits, see [`draft`]. The host fills in
//! the rest, shows the whole grant and writes exactly the one that was
//! confirmed. That starts nothing. Only the acceptance of a wish, see
//! `requests`, also submits the one piece of work that its grant is for.
//!
//! The shared plan of a team is described in `planning`. Its proposals and the
//! records of linked results are part of the same file.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::File,
    io::{ErrorKind, Read},
    num::{NonZeroU32, NonZeroU64},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::Instant,
};

use clap::{Args, Subcommand, ValueEnum};
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_private_regular,
    entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_home::{TrustStatus, project_key, project_trust_status, trust::TrustStore};
use harw_job_store::StoreError;
use harw_plan::{FilePlanStore, PlanId, RevisionId, TaskId};
use harw_plan_bridge::{
    team_contribution::{
        ApprovedArtifact, ApprovedArtifactReader as _, ArtifactRead, ContributionApproval,
        ContributionRequest, ContributionResult, ContributionSpec, ContributionStatus,
        INCIDENT_TEAM, MAX_ARTIFACT_BYTES, MAX_ASKS_PER_LEDGER, MAX_INCIDENT_REVIEWS,
        MAX_TEAM_BYTES, MAX_WORK_TOKENS, MAX_WORK_WALL_SECS, PeerReadGrant, ReturnSchema,
        TeamAuthority, TeamContributionRow, TeamContributionStore, TeamError, TeamHandle,
        TeamLedgerView, TeamLimit, TeamPeer, TeamResult, WorkTerms, asking_group,
        contribution_handle,
    },
    team_plan::PROPOSAL_PREFIX,
};
use harw_protocol::{
    PortError,
    uia::{
        ASSISTANT_COOPERATION_PAGE, ASSISTANT_COOPERATION_ROWS, ASSISTANT_DOMAIN_REVIEW_SECS,
        ASSISTANT_PROPOSAL_PAGE, AssistantBlockedReason as Blocked, AssistantCapability,
        AssistantContribution, AssistantContributionKind, AssistantContributionReceipt,
        AssistantContributionState as State, AssistantCooperationAction as Action,
        AssistantCooperationChange as Change, AssistantCooperationGrant,
        AssistantCooperationReply as Reply, AssistantCooperationRequest as Request,
        AssistantCooperationResult as Outcome, AssistantGrantPreview, AssistantGroup,
        AssistantGroupContent, AssistantGroupRole, AssistantInstanceId, AssistantInstanceKey,
        AssistantInstanceRef, AssistantRequestGrant, AssistantScope, AssistantSharedItem,
        AssistantStepEvidence, AssistantStepProposal, AssistantTaskOutcome, AssistantWorkGrant,
        AssistantWorkWish, CoordinatorRef,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, HostError,
    membership::VerifiedUserMembership,
    record::RecordStore,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::UNTIL_REVOKED,
};
use harw_types::{ApprovalActor, Clock, ContentDigest, DeviceId, NodeId, SystemClock};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    EvidenceDirectory, TeamSelection, TeamStorage, WORKING, check_plan_step, compare,
    contribution::{Launch, Submission, all_leave_room, launch, shared, submit_contribution},
    existing_ledger, matches_record, open_plan_at, open_private_plan, open_team_directory,
    owner_digest, owner_plan, owner_root, owner_storage,
    planning::{self, LinkRecord, Place, StoredProposal, peer_at},
    read_spec, requested_asking, requests, require_pinned, with_team_epoch, work_group, work_owner,
    work_pair, work_project, work_team,
};
use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_lifecycle::hosted_here,
    personal_uia_provision::{INVALID_CONFIRMATION, STORE, open_private},
    personal_uia_workbench::setup::{Source, identity},
    session_serve_remote::personal_uia::load_profile,
};

const VERSION: u8 = 1;
const FILE: &str = "groups.json";
const LOCK: &str = ".groups.lock";
const MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Archived teams included.
const MAX_GROUPS: usize = 64;
const MAX_SHARES: usize = 32;
/// Every ledger refuses more entries.
const MAX_ROWS: usize = MAX_INCIDENT_REVIEWS;
/// For one reserved ledger of work without a plan step, as for the requests
/// under a standing permission.
const MAX_WORK_PER_LEDGER: usize = MAX_ASKS_PER_LEDGER;
/// Begins the occurrences that follow from a request ID. Those that are counted
/// up may go on above one in the same ledger. The 52 bits leave room for that.
const DERIVED: u64 = 1 << 52;
/// Before accepted work without a worker is tried again.
const RESUME_PAUSE: SignedDuration = SignedDuration::from_mins(10);

#[derive(Args, Debug)]
pub(super) struct GroupArgs {
    /// Any current assistant of the owner. Needed only if there are several.
    #[arg(long)]
    instance: Option<String>,
    #[command(subcommand)]
    command: GroupCommand,
}

#[derive(Subcommand, Debug)]
enum GroupCommand {
    /// Create a team. Without a confirmation this only shows the review.
    Create {
        #[arg(long)]
        id: String,
        /// Exact AssistantGroupContent JSON.
        #[arg(long)]
        spec: PathBuf,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Replace the content of a team. The coordinator has to stay the same.
    Update {
        #[arg(long)]
        id: String,
        /// Revision of the team that this change is based on.
        #[arg(long)]
        expected: NonZeroU64,
        /// Exact AssistantGroupContent JSON.
        #[arg(long)]
        spec: PathBuf,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Choose another member as the coordinator.
    Reassign {
        #[arg(long)]
        id: String,
        #[arg(long)]
        expected: NonZeroU64,
        #[arg(long)]
        coordinator: String,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Archive a team. Its grants and contributions stay as they are.
    Archive {
        #[arg(long)]
        id: String,
        #[arg(long)]
        expected: NonZeroU64,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// List the teams, and the ledger teams that no team is named after.
    List {
        /// Also include archived teams.
        #[arg(long)]
        archived: bool,
    },
    /// Show one team with its grants and contributions.
    Show {
        #[arg(long)]
        id: String,
    },
}

#[derive(Args, Debug)]
pub(super) struct ShareArgs {
    /// Assistant over which the device may reach the teams.
    #[arg(long)]
    instance: String,
    /// Read the teams, also manage them, or withdraw the release.
    #[arg(long, value_enum)]
    access: Access,
    /// Confirm the exact review on the current catalog and grant.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum Access {
    Read,
    Manage,
    Off,
}

/// All teams of one owner and the devices they are released to.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Book {
    version: u8,
    pub(super) owner: AssistantScope,
    sharing_revision: u64,
    pub(super) groups: Vec<Team>,
    sharing: Vec<Share>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) proposals: Vec<StoredProposal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) links: Vec<LinkRecord>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Team {
    pub(super) id: String,
    pub(super) revision: NonZeroU64,
    pub(super) content: AssistantGroupContent,
    pub(super) archived: bool,
    /// Revision at which the present coordinator was chosen. A proposal of an
    /// earlier term is void.
    pub(super) coordinator_since: NonZeroU64,
}

impl Team {
    /// The shared limits of all work under the name of this team.
    pub(super) fn limit(&self) -> TeamLimit {
        let budget = &self.content.budget;
        TeamLimit {
            max_tokens: budget.max_tokens.get(),
            wall_secs: u64::from(budget.wall_secs.get()),
            deadline: self.content.deadline,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Share {
    device: DeviceId,
    instance: AssistantInstanceId,
    binding: ContentDigest,
    expires_at: Timestamp,
    revision: NonZeroU64,
    writable: bool,
    /// Whether the owner confirmed that this device can create grants. False
    /// for a release from before that right existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    creates: bool,
}

impl Book {
    pub(super) fn empty(owner: &AssistantScope) -> Self {
        Self {
            version: VERSION,
            owner: owner.clone(),
            sharing_revision: 0,
            groups: Vec::new(),
            sharing: Vec::new(),
            proposals: Vec::new(),
            links: Vec::new(),
        }
    }

    pub(super) fn team(&self, id: &str) -> Option<&Team> {
        self.groups.iter().find(|team| team.id == id)
    }

    /// The team that this ledger belongs to, by its exact name or by a name
    /// reserved for its standing permissions or its work without a plan step.
    pub(super) fn group_of(&self, ledger: &str) -> Option<&Team> {
        let Some((group, _)) = asking_group(ledger).or_else(|| work_group(ledger)) else {
            return self.team(ledger);
        };
        self.groups
            .iter()
            .find(|team| group_digest(&self.owner, &team.id).is_ok_and(|found| found == group))
    }

    /// Whether this ledger holds grants that the owner wrote for this team.
    pub(super) fn granted_in(&self, ledger: &str, group: &str) -> bool {
        ledger != INCIDENT_TEAM
            && (ledger == group
                || (work_group(ledger).is_some()
                    && self.group_of(ledger).is_some_and(|team| team.id == group)))
    }

    fn involving(&self, instance: &AssistantInstanceId) -> Involvement {
        let teams = self.groups.iter().filter_map(|team| {
            let members = &team.content.members;
            let member = members.iter().find(|row| row.instance == *instance)?;
            Some(Membership {
                id: team.id.clone(),
                revision: team.revision,
                role: member.role,
                coordinator: team.content.coordinator == *instance,
                archived: team.archived,
            })
        });
        let releases = self.sharing.iter().filter(|row| row.instance == *instance);
        Involvement {
            teams: teams.collect(),
            releases: releases
                .map(|row| Release {
                    device: row.device.clone(),
                    revision: row.revision,
                    expires_at: row.expires_at,
                    writable: row.writable,
                })
                .collect(),
        }
    }

    pub(super) fn valid_for(&self, owner: &AssistantScope) -> bool {
        self.version == VERSION
            && self.owner == *owner
            && self.groups.len() <= MAX_GROUPS
            && self.groups.iter().enumerate().all(|(index, team)| {
                let stored = Change::CreateGroup {
                    id: team.id.clone(),
                    content: Box::new(team.content.clone()),
                };
                stored.validate().is_ok()
                    && team.coordinator_since <= team.revision
                    && !self.groups[..index].iter().any(|other| other.id == team.id)
            })
            && self.sharing.len() <= MAX_SHARES
            && self.sharing.iter().enumerate().all(|(index, row)| {
                row.revision.get() <= self.sharing_revision
                    && !self.sharing[..index]
                        .iter()
                        .any(|other| other.device == row.device && other.instance == row.instance)
            })
            && planning::valid(self)
    }
}

pub(super) fn invalid() -> HostError {
    HostError::Storage("The team list is unavailable.".into())
}

pub(super) fn host_error(error: TeamError) -> HostError {
    match error {
        TeamError::Storage(StoreError::Contended { .. }) => busy(),
        TeamError::Denied => HostError::Revoked,
        _ => HostError::Storage("The team ledger is unavailable.".into()),
    }
}

pub(super) fn busy() -> HostError {
    HostError::Busy("The teams are in use.".into())
}

pub(super) fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| invalid())
}

/// The team in the reserved name of a ledger.
pub(super) fn group_digest(owner: &AssistantScope, id: &str) -> Result<ContentDigest, HostError> {
    digest(&("harw.team.request.group/v1", owner, id))
}

/// The limits of the team which this ledger can use, without what all other
/// ledgers of the team used or reserved. The ledger itself only counts its own
/// work. Nothing fits once the others have used up everything.
pub(super) fn limit_left(
    team: &Team,
    book: &Book,
    views: &[TeamLedgerView],
    ledger: &str,
) -> TeamLimit {
    let mut limit = team.limit();
    let others = views.iter().filter(|view| {
        view.team_id != ledger
            && book
                .group_of(&view.team_id)
                .is_some_and(|found| found.id == team.id)
    });
    for row in others.flat_map(|view| &view.contributions) {
        let (tokens, wall_secs) = row.reserved_use();
        limit.max_tokens = limit.max_tokens.saturating_sub(tokens);
        limit.wall_secs = limit.wall_secs.saturating_sub(wall_secs);
    }
    limit
}

/// Read one consistent state without a lock. An absent file is an empty book,
/// and nothing is created.
pub(super) fn read_book(directory: &File, owner: &AssistantScope) -> Result<Book, HostError> {
    let fd = directory.as_fd();
    let path = Path::new(FILE);
    match entry_type_at(fd, path)? {
        None => return Ok(Book::empty(owner)),
        Some(EntryType::File) => {}
        Some(_) => return Err(invalid()),
    }
    let file = open_beneath(fd, path, OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() > MAX_BYTES {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(invalid());
    }
    let book: Book = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    book.valid_for(owner).then_some(book).ok_or_else(invalid)
}

/// The book under its lock, which is only tried and never awaited.
pub(super) struct Locked<'a> {
    directory: &'a File,
    lock: File,
    pub(super) book: Book,
}

impl<'a> Locked<'a> {
    /// Only a writer creates the lock file.
    pub(super) fn open(
        directory: &'a File,
        owner: &AssistantScope,
        write: bool,
    ) -> Result<Self, HostError> {
        let fd = directory.as_fd();
        let path = Path::new(LOCK);
        if entry_type_at(fd, path)?.is_some_and(|kind| kind != EntryType::File) {
            return Err(invalid());
        }
        let mode = if write {
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            }
        } else {
            OpenMode::read_only()
        };
        let lock = open_beneath(fd, path, mode)?;
        ensure_private_regular(&lock)?;
        let held = if write {
            lock.try_lock()
        } else {
            lock.try_lock_shared()
        };
        held.map_err(|_| busy())?;
        if lock.metadata()?.nlink() != 1 || !same_file_at(fd, path, &lock)? {
            return Err(invalid());
        }
        let book = read_book(directory, owner)?;
        Ok(Self {
            directory,
            lock,
            book,
        })
    }

    /// `live` is checked again after the temporary file was written.
    pub(super) fn save(&self, book: &Book, live: &dyn Fn() -> bool) -> Result<(), HostError> {
        if !book.valid_for(&self.book.owner) {
            return Err(invalid());
        }
        let bytes = serde_json::to_vec(book).map_err(|_| invalid())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        let outcome = write_atomic_at_checked(
            self.directory.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
            || {
                if self.lock.metadata()?.nlink() != 1
                    || !same_file_at(self.directory.as_fd(), Path::new(LOCK), &self.lock)?
                    || !live()
                {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                Ok(())
            },
        )
        .map_err(|error| match error.kind() {
            ErrorKind::PermissionDenied => HostError::Revoked,
            _ => invalid(),
        })?;
        match outcome {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "The state of the teams is unclear. Read it again.".into(),
            )),
        }
    }
}

/// Result and measured use of one contribution. None stands for unknown use.
pub(super) struct Use {
    pub(super) request: ContributionRequest,
    pub(super) output: Option<ContributionResult>,
    pub(super) tokens: Option<u64>,
    pub(super) wall_secs: Option<u64>,
}

/// The present state in wire form, unfiltered and uncut.
#[derive(Default)]
pub(super) struct Rows {
    /// The time that these rows describe.
    pub(super) checked_at: Timestamp,
    groups: Vec<AssistantGroup>,
    pub(super) grants: Vec<AssistantCooperationGrant>,
    pub(super) contributions: Vec<AssistantContribution>,
    /// Ledger team of each contribution, also if no group has that name.
    pub(super) origins: BTreeMap<String, String>,
    pub(super) uses: BTreeMap<String, Use>,
    /// The contribution that already uses up a grant, by the ID of the grant.
    pub(super) slots: BTreeMap<String, String>,
    /// The exact terms of these used grants, by their ID.
    used_terms: BTreeMap<String, PeerReadGrant>,
    /// Ledger team of each grant. A reserved one is listed under its group.
    grant_ledgers: BTreeMap<String, String>,
    /// The grants with a derived occurrence, by their group and occurrence.
    derived: BTreeMap<(String, u64), String>,
    owner: Option<AssistantScope>,
    ledger_teams: Vec<String>,
    /// Filled by `planning::fill`, like the two below.
    pub(super) proposals: Vec<AssistantStepProposal>,
    pub(super) evidence: Vec<AssistantStepEvidence>,
    /// Present revision of the plan that a group works on, by group. A plan
    /// that cannot be read is missing.
    pub(super) plan_revisions: BTreeMap<String, u64>,
    /// Some plan was only in use by others. Its rows then look unknown without
    /// being so, and they must not pass for a state of the plan.
    pub(super) contended: bool,
    /// What an assistant may ask for by itself, see `requests`. None if the
    /// permissions cannot be read.
    requests: Option<Vec<AssistantRequestGrant>>,
    /// What assistants would like to ask for, read together with these.
    wishes: Option<Vec<AssistantWorkWish>>,
}

impl Rows {
    pub(super) fn build(
        book: &Book,
        views: &[TeamLedgerView],
        now: Timestamp,
        writable: bool,
        blocked: &dyn Fn(&TeamContributionRow) -> Option<Blocked>,
    ) -> Self {
        let mut rows = Self {
            checked_at: now,
            owner: Some(book.owner.clone()),
            ..Self::default()
        };
        for view in views {
            // The one permission stands for all grants of its reserved ledgers.
            let asking = asking_group(&view.team_id).is_some();
            let stepless = work_group(&view.team_id).is_some();
            if !asking && !stepless {
                rows.ledger_teams.push(view.team_id.clone());
            }
            let group = book.group_of(&view.team_id).map(|team| team.id.clone());
            // The reserved name of work without a step means nothing to the
            // owner, so its grants are listed under their team or not at all.
            let named = if stepless {
                group.clone()
            } else {
                (!asking).then(|| view.team_id.clone())
            };
            for (row, team) in view
                .grants
                .iter()
                .filter_map(|row| Some((row, named.clone()?)))
            {
                let grant = &row.grant;
                let terms = grant.work.as_ref();
                let used = contribution_handle(grant)
                    .ok()
                    .filter(|id| view.contributions.iter().any(|work| work.id == *id));
                if let Some(contribution) = used {
                    rows.slots
                        .insert(row.id.to_string(), contribution.to_string());
                    rows.used_terms.insert(row.id.to_string(), grant.clone());
                }
                rows.grant_ledgers
                    .insert(row.id.to_string(), view.team_id.clone());
                if let Some(group) = group.as_ref().filter(|_| grant.occurrence.get() >= DERIVED) {
                    rows.derived
                        .insert((group.clone(), grant.occurrence.get()), row.id.to_string());
                }
                rows.grants.push(AssistantCooperationGrant {
                    id: row.id.to_string(),
                    revision: grant.revision,
                    team,
                    group: group.clone(),
                    issuer: grant.issuer.instance.key.instance_id.clone(),
                    recipient: grant.recipient.instance.key.instance_id.clone(),
                    kind: terms.map_or(AssistantContributionKind::VerifyArtifact, |terms| {
                        terms.kind
                    }),
                    project: grant.project.clone(),
                    plan: grant.plan_id.as_str().to_owned(),
                    plan_revision: grant.plan_revision.value(),
                    step: grant.step.as_str().to_owned(),
                    // At most eight limits of 32 bits.
                    max_bytes: Some(
                        grant
                            .artifacts()
                            .map(|artifact| u64::from(artifact.max_bytes.get()))
                            .sum(),
                    ),
                    max_tokens: terms.map(|terms| terms.max_tokens.get()),
                    wall_secs: terms.map(|terms| u64::from(terms.wall_secs.get())),
                    // The grant holds limits, not sizes.
                    artifacts: grant
                        .artifacts()
                        .map(|artifact| AssistantSharedItem {
                            digest: artifact.digest,
                            bytes: None,
                        })
                        .collect(),
                    expires_at: grant.expires_at,
                    revoked: grant.revoked,
                    can_revoke: writable && !grant.revoked,
                });
            }
            for row in &view.contributions {
                let wire = contribution(row, group.clone(), now, writable, blocked);
                rows.origins.insert(wire.id.clone(), view.team_id.clone());
                rows.uses.insert(
                    wire.id.clone(),
                    Use {
                        request: row.receipt.request.clone(),
                        output: row.output.as_deref().cloned(),
                        tokens: row.tokens,
                        wall_secs: row.wall_secs,
                    },
                );
                rows.contributions.push(wire);
            }
        }
        rows.groups = book
            .groups
            .iter()
            .map(|team| {
                // One unknown use makes the sum unknown.
                let used = |measured: fn(&Use) -> Option<u64>| {
                    rows.contributions
                        .iter()
                        .filter(|row| row.group.as_ref() == Some(&team.id))
                        .try_fold(0_u64, |sum, row| {
                            sum.checked_add(rows.uses.get(&row.id).and_then(measured)?)
                        })
                };
                AssistantGroup {
                    id: team.id.clone(),
                    revision: team.revision,
                    content: team.content.clone(),
                    archived: team.archived,
                    used_wall_secs: used(|row| row.wall_secs),
                    used_tokens: used(|row| row.tokens),
                }
            })
            .collect();
        rows.groups.sort_by(|a, b| a.id.cmp(&b.id));
        rows.grants.sort_by(|a, b| {
            a.revoked
                .cmp(&b.revoked)
                .then_with(|| b.expires_at.cmp(&a.expires_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        // An unknown time sorts last.
        rows.contributions.sort_by(|a, b| {
            let newest = b.updated_at.cmp(&a.updated_at);
            newest.then_with(|| a.id.cmp(&b.id))
        });
        rows
    }

    /// Covers everything, so that sections read one after another can be
    /// recognised as one state regardless of their filter. Busy if a plan was
    /// in use, because the same state would look different a moment later.
    pub(super) fn snapshot(&self) -> Result<ContentDigest, HostError> {
        if self.contended {
            return Err(busy());
        }
        let state = digest(&(
            &self.groups,
            &self.grants,
            &self.contributions,
            &self.proposals,
            &self.evidence,
            &self.requests,
        ))?;
        match &self.wishes {
            Some(wishes) if !wishes.is_empty() => digest(&(state, wishes)),
            _ => Ok(state),
        }
    }

    /// Refuse the answer to a change of the shared plan while the plan is in
    /// use. Other changes do not depend on it.
    fn require_plan(&self, change: &Change) -> Result<(), HostError> {
        let planned = matches!(
            change,
            Change::ProposeSteps { .. } | Change::LinkEvidence { .. }
        );
        if planned && self.contended {
            return Err(HostError::Busy(
                "The plan is in use. The change may be saved already, so read the teams again."
                    .into(),
            ));
        }
        Ok(())
    }

    /// The contribution that uses up the grant of a request for work.
    fn requested(&self, grant: &str) -> Option<&AssistantContribution> {
        let id = self.slots.get(grant)?;
        self.contributions.iter().find(|row| row.id == *id)
    }

    /// The accepted work of one part of a task. None unless its grant is used
    /// by exactly this request and a job exists for it.
    fn accepted(&self, part: &Change) -> Option<&AssistantContribution> {
        let Change::RequestContribution { grant, .. } = part else {
            return None;
        };
        let row = self.requested(grant)?;
        let request = assignment(self.used_terms.get(grant)?, part)?;
        (row.work.is_some() && self.uses.get(&row.id)?.request == request).then_some(row)
    }

    /// The grant that a request of a device created.
    fn created(&self, change: &Change) -> Option<&AssistantCooperationGrant> {
        let Change::CreateGrant { grant } = change else {
            return None;
        };
        let (group, request) = (&grant.group, &grant.request_id);
        let owner = self.owner.as_ref()?;
        let occurrence = occurrence_of(owner, GrantOrigin::Device, group, request).ok()?;
        let id = self.derived.get(&(group.clone(), occurrence.get()))?;
        self.grants.iter().find(|row| row.id == *id)
    }

    fn wish(&self, id: &str) -> Option<&AssistantWorkWish> {
        self.wishes.iter().flatten().find(|row| row.id == *id)
    }

    /// The present revision of the object that a change names. For a change of
    /// the shared plan that is the revision of the plan.
    fn revision(&self, change: &Change) -> Option<u64> {
        match change {
            Change::CreateGroup { id, .. }
            | Change::UpdateGroup { id, .. }
            | Change::ReassignCoordinator { id, .. }
            | Change::ArchiveGroup { id, .. } => self
                .groups
                .iter()
                .find(|row| row.id == *id)
                .map(|row| row.revision),
            Change::RevokeGrant { id, .. } => self
                .grants
                .iter()
                .find(|row| row.id == *id)
                .map(|row| row.revision),
            Change::CancelContribution { id, .. } => self
                .contributions
                .iter()
                .find(|row| row.id == *id)
                .map(|row| row.revision),
            Change::RequestContribution { grant, .. } => {
                self.requested(grant).map(|row| row.revision)
            }
            // One number cannot stand for several parts. The first one does.
            Change::AssignTask { recipients, .. } => recipients
                .first()
                .and_then(|to| self.requested(&to.grant))
                .map(|row| row.revision),
            Change::ProposeSteps { group, .. } | Change::LinkEvidence { group, .. } => {
                return self.plan_revisions.get(group).copied();
            }
            Change::AllowRequests { id, .. } | Change::WithdrawRequests { id, .. } => self
                .requests
                .iter()
                .flatten()
                .find(|row| row.id == *id)
                .map(|row| row.revision),
            Change::CreateGrant { .. } => self.created(change).map(|row| row.revision),
            Change::AcceptWish { id, .. } | Change::DeclineWish { id, .. } => {
                self.wish(id).map(|row| row.revision)
            }
        }
        .map(NonZeroU64::get)
    }

    /// The written object as the answer to its change.
    fn saved(&self, change: &Change, replay: bool) -> Result<Outcome, HostError> {
        match change {
            Change::CreateGroup { id, .. }
            | Change::UpdateGroup { id, .. }
            | Change::ReassignCoordinator { id, .. }
            | Change::ArchiveGroup { id, .. } => self
                .groups
                .iter()
                .find(|row| row.id == *id)
                .cloned()
                .map(|group| Outcome::GroupSaved { group, replay }),
            Change::RevokeGrant { id, .. } => self
                .grants
                .iter()
                .find(|row| row.id == *id)
                .cloned()
                .map(|grant| Outcome::GrantRevoked { grant, replay }),
            Change::CancelContribution { id, .. } => self
                .contributions
                .iter()
                .find(|row| row.id == *id)
                .cloned()
                .map(|contribution| Outcome::ContributionSaved {
                    contribution,
                    replay,
                }),
            Change::RequestContribution { grant, .. } => {
                self.requested(grant)
                    .cloned()
                    .map(|contribution| Outcome::ContributionSaved {
                        contribution,
                        replay,
                    })
            }
            Change::AssignTask { recipients, .. } => {
                let parts = change.requests();
                let rows: Vec<_> = recipients
                    .iter()
                    .zip(&parts)
                    .map(|(to, part)| AssistantTaskOutcome {
                        recipient: to.recipient.clone(),
                        contribution: self.accepted(part).cloned(),
                    })
                    .collect();
                rows.iter()
                    .any(|row| row.contribution.is_some())
                    .then_some(Outcome::TaskAssigned { rows, replay })
            }
            Change::ProposeSteps {
                group,
                plan_revision,
            } => {
                let open = self.proposals.iter().filter(|row| {
                    row.group == *group
                        && row.plan_revision == *plan_revision
                        && row.contribution.is_none()
                        && row.stale == Some(false)
                });
                counted(open.count()).map(|proposals| Outcome::StepsProposed {
                    group: group.clone(),
                    plan_revision: *plan_revision,
                    proposals,
                })
            }
            Change::LinkEvidence {
                group,
                plan_revision,
            } => {
                let content = self.groups.iter().find(|row| row.id == *group);
                let goal = content.and_then(|row| planning::plan_goal(&row.content));
                let linked = self.evidence.iter().filter(|row| {
                    row.plan_revision == *plan_revision
                        && row.linked == Some(true)
                        && goal.is_some_and(|(project, plan, _)| {
                            row.project == project && row.plan == plan
                        })
                });
                let current = self.plan_revisions.get(group);
                counted(linked.count())
                    .zip(current)
                    .map(|(linked, current)| Outcome::EvidenceLinked {
                        group: group.clone(),
                        plan_revision: *current,
                        linked,
                    })
            }
            Change::AllowRequests { id, .. } | Change::WithdrawRequests { id, .. } => self
                .requests
                .iter()
                .flatten()
                .find(|row| row.id == *id)
                .cloned()
                .map(|grant| Outcome::RequestsSaved { grant, replay }),
            Change::CreateGrant { .. } => self
                .created(change)
                .cloned()
                .map(|grant| Outcome::GrantCreated { grant, replay }),
            Change::AcceptWish { id, .. } => {
                let accepted = self.wish(id).and_then(|row| row.contribution.as_ref());
                accepted
                    .and_then(|id| self.contributions.iter().find(|row| row.id == *id))
                    .cloned()
                    .map(|contribution| Outcome::ContributionSaved {
                        contribution,
                        replay,
                    })
            }
            Change::DeclineWish { id, .. } => self
                .wish(id)
                .cloned()
                .map(|wish| Outcome::WishDeclined { wish, replay }),
        }
        .ok_or(HostError::Revoked)
    }

    /// One page of a section. None for a preview or a change.
    fn section(&self, action: &Action) -> Result<Option<Outcome>, HostError> {
        Ok(Some(match action {
            Action::Groups { archived, offset } => {
                let listed = self.groups.iter().filter(|row| *archived || !row.archived);
                let (rows, next_offset) = page(listed, *offset);
                Outcome::Groups { rows, next_offset }
            }
            Action::Grants { group, offset } => {
                let listed = self
                    .grants
                    .iter()
                    .filter(|row| group.is_none() || row.group == *group);
                let (rows, next_offset) = page(listed, *offset);
                Outcome::Grants { rows, next_offset }
            }
            Action::Requests { offset, ask_first } => {
                let listed = self.requests.as_ref().ok_or_else(invalid)?;
                // A client that does not know this kind could read no row.
                let known = listed.iter().filter(|row| *ask_first || !row.ask_first);
                let (rows, next_offset) = page(known, *offset);
                Outcome::Requests { rows, next_offset }
            }
            Action::Wishes { offset } => {
                let listed = self.wishes.as_ref().ok_or_else(invalid)?;
                let (rows, next_offset) = page_of(listed.iter(), *offset, ASSISTANT_PROPOSAL_PAGE);
                Outcome::Wishes { rows, next_offset }
            }
            Action::Contributions { group, offset } => {
                let listed = self
                    .contributions
                    .iter()
                    .filter(|row| group.is_none() || row.group == *group);
                let (rows, next_offset) = page(listed, *offset);
                Outcome::Contributions { rows, next_offset }
            }
            Action::Receipt { contribution } => {
                let row = self
                    .contributions
                    .iter()
                    .find(|row| row.id == *contribution)
                    .ok_or(HostError::NotFound)?;
                let used = self.uses.get(contribution).ok_or(HostError::NotFound)?;
                Outcome::Receipt {
                    receipt: Box::new(AssistantContributionReceipt {
                        contribution: row.clone(),
                        output: used.output.clone(),
                        tokens: used.tokens,
                        wall_secs: used.wall_secs,
                    }),
                }
            }
            Action::Compare { contribution } => Outcome::Comparison {
                comparison: Box::new(compare::comparison(self, contribution)?),
            },
            Action::Proposals { group, offset } => {
                let listed = self
                    .proposals
                    .iter()
                    .filter(|row| group.as_ref().is_none_or(|group| row.group == *group));
                let (rows, next_offset) = page_of(listed, *offset, ASSISTANT_PROPOSAL_PAGE);
                Outcome::Proposals { rows, next_offset }
            }
            Action::Evidence { group, offset } => {
                let listed = self
                    .evidence
                    .iter()
                    .filter(|row| group.is_none() || row.group == *group);
                let (rows, next_offset) = page(listed, *offset);
                Outcome::Evidence { rows, next_offset }
            }
            Action::Preview { .. } | Action::Apply { .. } => return Ok(None),
        }))
    }
}

fn contribution(
    row: &TeamContributionRow,
    group: Option<String>,
    now: Timestamp,
    writable: bool,
    blocked: &dyn Fn(&TeamContributionRow) -> Option<Blocked>,
) -> AssistantContribution {
    let request = &row.receipt.request;
    let (state, blocked, result) = match row.receipt.status {
        ContributionStatus::Admitted => match blocked(row) {
            Some(reason) => (State::Blocked, Some(reason), None),
            None => (State::Admitted, None, None),
        },
        ContributionStatus::Pending if row.running => (State::Running, None, None),
        ContributionStatus::Pending => (State::OutcomeUnknown, None, None),
        ContributionStatus::Verified { evidence } => {
            (State::Completed, None, Some(evidence.digest))
        }
        ContributionStatus::Failed => (State::Failed, None, None),
        ContributionStatus::Cancelled { started: true } => (State::Cancelled, None, None),
        ContributionStatus::Cancelled { started: false }
        | ContributionStatus::CancelledBeforeDispatch => (State::CancelledBeforeStart, None, None),
    };
    AssistantContribution {
        id: row.id.to_string(),
        revision: row.revision,
        work: row.work.clone(),
        group,
        issuer: request.issuer.instance.key.instance_id.clone(),
        recipient: request.recipient.instance.key.instance_id.clone(),
        kind: request
            .work
            .as_ref()
            .map_or(AssistantContributionKind::VerifyArtifact, |spec| spec.kind),
        // The step of a reserved ledger is in no shared plan.
        step: (asking_group(&request.team_id).is_none() && work_group(&request.team_id).is_none())
            .then(|| request.step.as_str().to_owned()),
        state,
        blocked,
        // Only the ledger is compared here, never the plan itself.
        stale: (row.approval == ContributionApproval::PlanChanged).then_some(true),
        result,
        updated_at: row.updated_at.filter(|at| *at <= now),
        can_cancel: writable && matches!(state, State::Blocked | State::Admitted | State::Running),
    }
}

/// Why admitted work cannot start. An approval that ended comes first.
fn blocked_reason(
    approval: ContributionApproval,
    available: &dyn Fn() -> bool,
    open: &dyn Fn() -> bool,
) -> Option<Blocked> {
    match approval {
        ContributionApproval::PlanChanged => Some(Blocked::PlanChanged),
        ContributionApproval::Missing => Some(Blocked::GrantMissing),
        ContributionApproval::Revoked => Some(Blocked::GrantRevoked),
        ContributionApproval::Expired => Some(Blocked::GrantExpired),
        ContributionApproval::Current if !available() => Some(Blocked::MemberUnavailable),
        ContributionApproval::Current if !open() => Some(Blocked::WorkPaused),
        ContributionApproval::Current => None,
    }
}

/// Whether this work may still begin after a restart of the coordinator. Only
/// accepted model work does, and never the review of an incident.
fn continues_later(row: &TeamContributionRow) -> bool {
    let request = &row.receipt.request;
    row.work.is_some() && request.work.is_some() && request.team_id != INCIDENT_TEAM
}

/// Why model work with a current approval still cannot start.
fn waiting_reason(row: &TeamContributionRow, now: Timestamp) -> Option<Blocked> {
    let spec = row.receipt.request.work.as_deref()?;
    if spec.deadline <= now {
        Some(Blocked::DeadlinePassed)
    } else {
        row.open_dependencies.then_some(Blocked::DependencyOpen)
    }
}

/// The size of a finished change. None if nothing is left of it.
fn counted(rows: usize) -> Option<u16> {
    let rows = rows.min(usize::from(ASSISTANT_COOPERATION_ROWS));
    u16::try_from(rows).ok().filter(|rows| *rows > 0)
}

/// One page and the offset of the next one, within the rows a section lists.
fn page<'a, T: Clone + 'a>(
    rows: impl Iterator<Item = &'a T>,
    offset: u16,
) -> (Vec<T>, Option<u16>) {
    page_of(rows, offset, ASSISTANT_COOPERATION_PAGE)
}

fn page_of<'a, T: Clone + 'a>(
    rows: impl Iterator<Item = &'a T>,
    offset: u16,
    size: usize,
) -> (Vec<T>, Option<u16>) {
    let listed: Vec<&T> = rows.take(usize::from(ASSISTANT_COOPERATION_ROWS)).collect();
    let start = usize::from(offset).min(listed.len());
    let page: Vec<T> = listed[start..]
        .iter()
        .take(size)
        .map(|row| (*row).clone())
        .collect();
    let end = start + page.len();
    let next = (page.len() == size && end < listed.len())
        .then(|| u16::try_from(end).ok())
        .flatten();
    (page, next)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    /// The present revision, or None if the object does not exist.
    Conflict(Option<u64>),
    Protected,
    /// The object already is the exact result of this change.
    Done,
    Ready,
}

/// `members` reports whether every member of a content is a current assistant
/// of this owner on this coordinator.
fn decide(
    book: &Book,
    rows: &Rows,
    change: &Change,
    now: Timestamp,
    members: &dyn Fn(&AssistantGroupContent) -> Result<bool, HostError>,
) -> Result<Decision, HostError> {
    let settled = |revision: NonZeroU64, expected: u64, applied: bool| {
        if applied && expected.checked_add(1) == Some(revision.get()) {
            Decision::Done
        } else {
            Decision::Conflict(Some(revision.get()))
        }
    };
    let allowed = match change {
        Change::CreateGroup { id, content } => match book.team(id) {
            Some(team) => {
                let created = team.revision == NonZeroU64::MIN && !team.archived;
                return Ok(settled(
                    team.revision,
                    0,
                    created && team.content == **content,
                ));
            }
            None => {
                asking_group(id).is_none()
                    && work_group(id).is_none()
                    && book.groups.len() < MAX_GROUPS
                    && content.deadline > now
                    && members(content)?
            }
        },
        Change::UpdateGroup { id, expected, .. }
        | Change::ReassignCoordinator { id, expected, .. }
        | Change::ArchiveGroup { id, expected } => {
            let Some(team) = book.team(id) else {
                return Ok(Decision::Conflict(None));
            };
            if team.revision.get() != *expected {
                return Ok(settled(team.revision, *expected, resulted(team, change)));
            }
            !team.archived
                && match change {
                    Change::UpdateGroup { content, .. } => {
                        content.coordinator == team.content.coordinator
                            && content.deadline > now
                            && members(content)?
                    }
                    Change::ReassignCoordinator { coordinator, .. } => {
                        *coordinator != team.content.coordinator
                            && match only_member(&team.content, coordinator) {
                                Some(content) => members(&content)?,
                                None => false,
                            }
                    }
                    _ => true,
                }
        }
        Change::RevokeGrant { id, expected } => {
            let Some(grant) = rows.grants.iter().find(|row| row.id == *id) else {
                return Ok(Decision::Conflict(None));
            };
            if grant.revision.get() != *expected {
                return Ok(settled(grant.revision, *expected, grant.revoked));
            }
            !grant.revoked
        }
        Change::CancelContribution { id, expected } => {
            let Some(row) = rows.contributions.iter().find(|row| row.id == *id) else {
                return Ok(Decision::Conflict(None));
            };
            if row.revision.get() != *expected {
                let finished = matches!(
                    row.state,
                    State::Completed
                        | State::Failed
                        | State::Cancelled
                        | State::CancelledBeforeStart
                );
                return Ok(settled(row.revision, *expected, finished));
            }
            row.can_cancel
        }
        // Needs more than the listed rows, see `Visit::decide`.
        Change::RequestContribution { .. }
        | Change::AssignTask { .. }
        | Change::ProposeSteps { .. }
        | Change::LinkEvidence { .. }
        | Change::AllowRequests { .. }
        | Change::WithdrawRequests { .. }
        | Change::CreateGrant { .. }
        | Change::AcceptWish { .. }
        | Change::DeclineWish { .. } => false,
    };
    Ok(if allowed {
        Decision::Ready
    } else {
        Decision::Protected
    })
}

/// A request for work, as far as the teams and the ledger settle it.
pub(super) enum Asked {
    Settled(Decision),
    /// The same request is stored already.
    Stored(Box<ContributionRequest>),
    /// Allowed, unless an assistant, the plan or an artifact forbids it.
    Open(Box<Assignment>),
}

pub(super) struct Assignment {
    pub(super) request: ContributionRequest,
    limit: TeamLimit,
    /// An interrupted admission. The ledger already counts its budget.
    counted: bool,
}

/// `issuer` is the assistant over which the request came.
pub(super) fn requested(
    book: &Book,
    views: &[TeamLedgerView],
    change: &Change,
    issuer: &AssistantInstanceId,
    now: Timestamp,
) -> Asked {
    let conflict = |revision: Option<NonZeroU64>| {
        Asked::Settled(Decision::Conflict(revision.map(NonZeroU64::get)))
    };
    let protected = || Asked::Settled(Decision::Protected);
    let Change::RequestContribution {
        request_id,
        group,
        grant,
        grant_revision,
        ..
    } = change
    else {
        return protected();
    };
    let named = views
        .iter()
        .filter(|view| book.granted_in(&view.team_id, group))
        .find_map(|view| {
            let row = view
                .grants
                .iter()
                .find(|row| row.id.to_string() == *grant)?;
            Some((view, &row.grant))
        });
    let Some((view, granted)) = named else {
        return conflict(None);
    };
    let Some(team) = book.team(group) else {
        return protected();
    };
    let request = assignment(granted, change);
    let slot = contribution_handle(granted)
        .ok()
        .and_then(|id| view.contributions.iter().find(|row| row.id == id));
    if let Some(row) = slot {
        if request.as_ref() != Some(&row.receipt.request) {
            return conflict(Some(row.revision));
        }
        if row.work.is_some() {
            return Asked::Stored(Box::new(row.receipt.request.clone()));
        }
        // Without a job only an interrupted admission can still go on.
        if row.receipt.status != ContributionStatus::Admitted {
            return conflict(Some(row.revision));
        }
    }
    if granted.revision != *grant_revision {
        return conflict(Some(granted.revision));
    }
    let Some(request) = request else {
        return protected();
    };
    let (Some(terms), Some(spec)) = (&granted.work, request.work.as_deref()) else {
        return protected();
    };
    let limit = limit_left(team, book, views, &view.team_id);
    let member = |instance: &AssistantInstanceId| {
        let mut members = team.content.members.iter();
        members.any(|member| member.instance == *instance)
    };
    let known = |work| {
        let mut rows = view.contributions.iter();
        rows.any(|row| row.work.as_ref() == Some(work))
    };
    let allowed = !team.archived
        && team.content.deadline > now
        && !granted.revoked
        && granted.expires_at > now
        && granted.issuer.instance.key.instance_id == *issuer
        && member(issuer)
        && member(&granted.recipient.instance.key.instance_id)
        && spec.max_tokens <= terms.max_tokens
        && spec.wall_secs <= terms.wall_secs
        && spec.deadline > now
        && spec.deadline <= granted.expires_at
        && spec.deadline <= team.content.deadline
        && spec.dependencies.iter().all(known)
        // An approval has to match the proposal as it is stored now.
        && (!request_id.starts_with(PROPOSAL_PREFIX)
            || planning::approvable(book, views, change))
        // An interrupted admission is counted among the rows already.
        && (slot.is_some() || limit.admits(&view.contributions, spec));
    if !allowed {
        return protected();
    }
    Asked::Open(Box::new(Assignment {
        request,
        limit,
        counted: slot.is_some(),
    }))
}

/// All parts of a change that requests work.
#[derive(Default)]
pub(super) struct Parts {
    pub(super) open: Vec<Assignment>,
    /// Accepted before. These are never requested again.
    pub(super) stored: Vec<ContributionRequest>,
}

/// As [`requested`], for every part of a change. The first part that is not
/// allowed settles the whole change, so that nothing is accepted of it.
pub(super) fn requested_all(
    book: &Book,
    views: &[TeamLedgerView],
    change: &Change,
    issuer: &AssistantInstanceId,
    now: Timestamp,
) -> Result<Parts, Decision> {
    let requests = change.requests();
    if requests.is_empty() {
        return Err(Decision::Protected);
    }
    let mut parts = Parts::default();
    for part in &requests {
        match requested(book, views, part, issuer, now) {
            Asked::Settled(decision) => return Err(decision),
            Asked::Stored(request) => parts.stored.push(*request),
            Asked::Open(assignment) => parts.open.push(*assignment),
        }
    }
    if fit_together(views, &parts.open) {
        Ok(parts)
    } else {
        Err(Decision::Protected)
    }
}

/// Whether the new parts also fit the limits of the team in sum. Each one was
/// only compared with them on its own. Their grants can lie in several ledgers
/// of the team. The limit of the first one leaves out what the others used, so
/// with its own rows it covers the whole team.
fn fit_together(views: &[TeamLedgerView], open: &[Assignment]) -> bool {
    let mut new = open.iter().filter(|part| !part.counted);
    let Some(first) = new.next() else {
        return true;
    };
    let Some(mut sum) = first.request.work.as_deref().cloned() else {
        return false;
    };
    for part in new {
        let added = part.request.work.as_deref().and_then(|spec| {
            Some((
                sum.max_tokens.checked_add(spec.max_tokens.get())?,
                sum.wall_secs.checked_add(spec.wall_secs.get())?,
                sum.deadline.max(spec.deadline),
            ))
        });
        let Some((max_tokens, wall_secs, deadline)) = added else {
            return false;
        };
        (sum.max_tokens, sum.wall_secs, sum.deadline) = (max_tokens, wall_secs, deadline);
    }
    views
        .iter()
        .find(|view| view.team_id == first.request.team_id)
        .is_some_and(|view| first.limit.admits(&view.contributions, &sum))
}

/// Who asked for a new grant. Their request IDs never meet.
#[derive(Clone, Copy)]
pub(super) enum GrantOrigin {
    /// A device that manages the team.
    Device,
    /// An assistant whose wish the owner accepts.
    Wish,
}

/// What the owner decides about a new grant.
pub(super) struct GrantTerms<'a> {
    pub(super) origin: GrantOrigin,
    pub(super) request_id: &'a str,
    pub(super) group: &'a str,
    pub(super) recipient: &'a AssistantInstanceId,
    pub(super) kind: AssistantContributionKind,
    /// The primary artifact.
    pub(super) text: &'a str,
    /// What the recipient is asked to do.
    pub(super) brief: &'a str,
    pub(super) step: Option<&'a str>,
    /// Finished contributions of the same team.
    pub(super) results: &'a [String],
    pub(super) max_tokens: NonZeroU64,
    pub(super) wall_secs: NonZeroU32,
    pub(super) expires_at: Timestamp,
}

impl<'a> From<&'a AssistantWorkGrant> for GrantTerms<'a> {
    fn from(grant: &'a AssistantWorkGrant) -> Self {
        Self {
            origin: GrantOrigin::Device,
            request_id: &grant.request_id,
            group: &grant.group,
            recipient: &grant.recipient,
            kind: grant.kind,
            text: &grant.brief,
            brief: &grant.brief,
            step: grant.step.as_deref(),
            results: &grant.results,
            max_tokens: grant.max_tokens,
            wall_secs: grant.wall_secs,
            expires_at: grant.expires_at,
        }
    }
}

/// The same request always has the same place in a ledger, so repeating it
/// finds its grant again.
pub(super) fn occurrence_of(
    owner: &AssistantScope,
    origin: GrantOrigin,
    group: &str,
    request_id: &str,
) -> Result<NonZeroU64, HostError> {
    let origin = match origin {
        GrantOrigin::Device => "created",
        GrantOrigin::Wish => "wish",
    };
    let named = digest(&("harw.team.work-grant/v1", origin, owner, group, request_id))?;
    let mut head = [0; 8];
    head.copy_from_slice(&named.as_bytes()[..8]);
    NonZeroU64::new(DERIVED | (u64::from_be_bytes(head) >> 12)).ok_or_else(invalid)
}

/// An approved artifact and exactly the bytes behind it.
type Part = (ApprovedArtifact, Vec<u8>);

fn part(bytes: Vec<u8>) -> Option<Part> {
    let size = u32::try_from(bytes.len()).ok().and_then(NonZeroU32::new)?;
    let artifact = ApprovedArtifact {
        digest: ContentDigest::of(&bytes),
        max_bytes: size,
    };
    (size.get() <= MAX_ARTIFACT_BYTES).then_some((artifact, bytes))
}

/// A new grant as it would be written, or the one that its request has already.
pub(super) struct Drafted {
    /// For a new grant without a plan step the plan revision is still open,
    /// because its private plan may not exist yet.
    grant: PeerReadGrant,
    /// Whether the ledger has this grant.
    stored: bool,
    parts: Vec<Part>,
    issuer: PersonalUiaRecord,
    recipient: PersonalUiaRecord,
    group: String,
    brief: String,
    /// What its ledger can use of the limits of the team.
    limit: TeamLimit,
}

pub(super) enum Draft {
    Settled(Decision),
    /// The ledger accepts no such request, or the texts leave no room for an
    /// answer.
    Unfit,
    Stored(Box<Drafted>),
    Open(Box<Drafted>),
}

/// A finished result by its handle, as far as the ledgers have it.
fn finished<'v>(
    views: &'v [TeamLedgerView],
    id: &str,
) -> Option<(&'v TeamLedgerView, &'v TeamContributionRow, ArtifactRead)> {
    views.iter().find_map(|view| {
        let mut rows = view.contributions.iter();
        let row = rows.find(|row| row.id.to_string() == id)?;
        match row.receipt.status {
            ContributionStatus::Verified { evidence } => Some((view, row, evidence)),
            _ => None,
        }
    })
}

/// The stored result, if it is exactly its verified evidence.
fn result_part(row: &TeamContributionRow, evidence: ArtifactRead) -> Option<Part> {
    let (artifact, bytes) = part(serde_json::to_vec(row.output.as_deref()?).ok()?)?;
    (artifact.digest == evidence.digest && artifact.max_bytes.get() == evidence.bytes)
        .then_some((artifact, bytes))
}

/// A result that the recipient of these terms may read. Another team, the
/// review of an incident and a revoked approval refuse it, and nobody reviews
/// an own result.
fn shareable(
    book: &Book,
    views: &[TeamLedgerView],
    terms: &GrantTerms<'_>,
    id: &str,
) -> Option<Part> {
    let (view, row, evidence) = finished(views, id)?;
    let author = &row.receipt.request.recipient.instance.key.instance_id;
    let allowed = view.team_id != INCIDENT_TEAM
        && book
            .group_of(&view.team_id)
            .is_some_and(|team| team.id == terms.group)
        && !matches!(
            row.approval,
            ContributionApproval::Revoked | ContributionApproval::Missing
        )
        && (terms.kind != AssistantContributionKind::Review || author != terms.recipient);
    if !allowed {
        return None;
    }
    result_part(row, evidence)
}

/// Whether the stored grant of this request has these terms.
fn repeats(
    stored: &PeerReadGrant,
    views: &[TeamLedgerView],
    terms: &GrantTerms<'_>,
    issuer: &AssistantInstanceId,
) -> bool {
    let named: Option<Vec<ContentDigest>> =
        std::iter::once(Some(ContentDigest::of(terms.text.as_bytes())))
            .chain(
                terms
                    .results
                    .iter()
                    .map(|id| finished(views, id).map(|(_, _, evidence)| evidence.digest)),
            )
            .collect();
    let placed = match terms.step {
        Some(step) => stored.team_id == terms.group && stored.step.as_str() == step,
        None => work_group(&stored.team_id).is_some(),
    };
    placed
        && stored.issuer.instance.key.instance_id == *issuer
        && stored.recipient.instance.key.instance_id == *terms.recipient
        && stored.expires_at == terms.expires_at
        && stored.work.as_ref().is_some_and(|work| {
            work.kind == terms.kind
                && work.max_tokens == terms.max_tokens
                && work.wall_secs == terms.wall_secs
        })
        && named.is_some_and(|named| stored.artifacts().map(|artifact| artifact.digest).eq(named))
}

/// Whether a ledger can take one more grant for this many bytes.
fn has_room(view: &TeamLedgerView, rows: usize, team_bytes: NonZeroU64, new: u64) -> bool {
    let reserved = view
        .contributions
        .iter()
        .map(|row| u64::from(row.receipt.reserved_bytes))
        .fold(new, u64::saturating_add);
    view.grants.len().max(view.contributions.len()) < rows && reserved <= team_bytes.get()
}

/// The ledger of a grant for a plan step, with its fixed byte limit. None if
/// it belongs to another plan or a later revision, or if it is full.
fn step_ledger(
    views: &[TeamLedgerView],
    group: &str,
    place: &Place,
    new: u64,
) -> Option<(String, NonZeroU64)> {
    let standard = NonZeroU64::new(MAX_TEAM_BYTES)?;
    let Some(view) = views.iter().find(|view| view.team_id == group) else {
        return Some((group.to_owned(), standard));
    };
    let granted = view.grants.iter().map(|row| {
        let grant = &row.grant;
        (&grant.project, &grant.plan_id, grant.plan_revision)
    });
    let worked = view.contributions.iter().map(|row| {
        let request = &row.receipt.request;
        (&request.project, &request.plan_id, request.plan_revision)
    });
    let follows = granted.chain(worked).all(|(project, plan, revision)| {
        *project == place.project && *plan == place.plan && revision <= place.revision
    });
    let limit = view
        .grants
        .first()
        .map_or(standard, |row| row.grant.team_bytes);
    (follows && has_room(view, MAX_ROWS, limit, new)).then(|| (group.to_owned(), limit))
}

/// The ledger for the next grant of this group without a plan step. None if no
/// further one can be started.
fn stepless_ledger(
    owner: &AssistantScope,
    views: &[TeamLedgerView],
    group: &str,
    new: u64,
) -> Result<Option<(String, NonZeroU64)>, HostError> {
    let group = group_digest(owner, group)?;
    let limit = NonZeroU64::new(MAX_TEAM_BYTES).ok_or_else(invalid)?;
    let newest = views
        .iter()
        .filter_map(|view| {
            let (found, series) = work_group(&view.team_id)?;
            (found == group).then_some((series, view))
        })
        .max_by_key(|(series, _)| *series);
    let series = match newest {
        Some((_, view)) if has_room(view, MAX_WORK_PER_LEDGER, limit, new) => {
            return Ok(Some((view.team_id.clone(), limit)));
        }
        Some((series, _)) => series.checked_add(1),
        None => Some(0),
    };
    Ok(series
        .filter(|_| views.len() < requests::MAX_LEDGERS)
        .map(|series| (work_team(group, series), limit)))
}

/// Everything that a new grant would contain. `place` is the step that the
/// terms name, if the plan has it. Nothing is written or reserved.
pub(super) fn draft(
    book: &Book,
    views: &[TeamLedgerView],
    terms: &GrantTerms<'_>,
    (issuer, recipient): (&PersonalUiaRecord, &PersonalUiaRecord),
    epoch: NonZeroU64,
    place: Option<Place>,
    now: Timestamp,
) -> Result<Draft, HostError> {
    let protected = || Ok(Draft::Settled(Decision::Protected));
    let own = &issuer.instance.instance_id;
    let occurrence = occurrence_of(&book.owner, terms.origin, terms.group, terms.request_id)?;
    let Some(team) = book.team(terms.group) else {
        return protected();
    };
    let ledgers = || {
        views
            .iter()
            .filter(|view| book.granted_in(&view.team_id, terms.group))
    };
    let drafted = |grant: PeerReadGrant, stored: bool, parts: Vec<Part>| {
        Box::new(Drafted {
            limit: limit_left(team, book, views, &grant.team_id),
            grant,
            stored,
            parts,
            issuer: issuer.clone(),
            recipient: recipient.clone(),
            group: terms.group.to_owned(),
            brief: terms.brief.to_owned(),
        })
    };
    let mut granted = ledgers().flat_map(|view| &view.grants);
    if let Some(row) = granted.find(|row| row.grant.occurrence == occurrence) {
        if !repeats(&row.grant, views, terms, own) {
            let revision = row.grant.revision.get();
            return Ok(Draft::Settled(Decision::Conflict(Some(revision))));
        }
        let results = terms
            .results
            .iter()
            .filter_map(|id| finished(views, id))
            .filter_map(|(_, row, evidence)| result_part(row, evidence));
        let parts = part(terms.text.as_bytes().to_vec())
            .into_iter()
            .chain(results)
            .collect();
        return Ok(Draft::Stored(drafted(row.grant.clone(), true, parts)));
    }
    // Its plan revision may be gone with the grant, but the work is not.
    let mut worked = ledgers().flat_map(|view| &view.contributions);
    if let Some(row) = worked.find(|row| row.receipt.request.occurrence == occurrence) {
        let revision = row.revision.get();
        return Ok(Draft::Settled(Decision::Conflict(Some(revision))));
    }
    let member = |record: &PersonalUiaRecord| {
        let mut members = team.content.members.iter();
        record.is_active() && members.any(|member| member.instance == record.instance.instance_id)
    };
    let allowed = !team.archived
        && team.content.deadline > now
        && issuer.instance != recipient.instance
        && recipient.instance.instance_id == *terms.recipient
        && member(issuer)
        && member(recipient)
        && recipient.model_route.is_some()
        && terms.expires_at > now
        && terms.expires_at <= team.content.deadline
        && terms.step.is_some() == place.is_some();
    if !allowed {
        return protected();
    }
    let parts: Option<Vec<Part>> = std::iter::once(part(terms.text.as_bytes().to_vec()))
        .chain(
            terms
                .results
                .iter()
                .map(|id| shareable(book, views, terms, id)),
        )
        .collect();
    let Some(parts) = parts else {
        return protected();
    };
    let distinct = parts.iter().enumerate().all(|(index, (artifact, _))| {
        !parts[..index]
            .iter()
            .any(|(other, _)| other.digest == artifact.digest)
    });
    let Some(((artifact, _), others)) = parts.split_first().filter(|_| distinct) else {
        return protected();
    };
    let new: u64 = parts
        .iter()
        .map(|(artifact, _)| u64::from(artifact.max_bytes.get()))
        .sum();
    let (ledger, place) = match place {
        Some(place) => (step_ledger(views, terms.group, &place, new), place),
        None => {
            let owner = owner_digest(&book.owner).map_err(host_error)?;
            let place = Place {
                project: work_project(owner),
                plan: PlanId::new(WORKING.plan),
                revision: RevisionId::new(0),
                step: TaskId::new(WORKING.step),
            };
            let ledger = stepless_ledger(&book.owner, views, terms.group, new)?;
            (ledger, place)
        }
    };
    let Some((team_id, team_bytes)) = ledger else {
        return protected();
    };
    let grant = PeerReadGrant {
        team_id,
        project: place.project,
        plan_id: place.plan,
        plan_revision: place.revision,
        step: place.step,
        contribution_revision: NonZeroU64::MIN,
        occurrence,
        issuer: peer_at(epoch, issuer),
        recipient: peer_at(epoch, recipient),
        artifact: *artifact,
        revision: NonZeroU64::MIN,
        expires_at: terms.expires_at,
        team_bytes,
        revoked: false,
        work: Some(WorkTerms {
            kind: terms.kind,
            artifacts: others.iter().map(|(artifact, _)| *artifact).collect(),
            max_tokens: terms.max_tokens,
            wall_secs: terms.wall_secs,
        }),
    };
    // The largest request that this grant is meant for.
    let texts: Option<Vec<&str>> = parts
        .iter()
        .map(|(_, bytes)| std::str::from_utf8(bytes).ok())
        .collect();
    let request = requests::derived_request(&grant, terms.request_id.to_owned(), terms.brief);
    let (Some(texts), Some(request)) = (texts, request) else {
        return Ok(Draft::Unfit);
    };
    let bounded =
        terms.max_tokens.get() <= MAX_WORK_TOKENS && terms.wall_secs.get() <= MAX_WORK_WALL_SECS;
    if !bounded || !requests::well_formed(&grant, &request) || !all_leave_room(&request, &texts) {
        return Ok(Draft::Unfit);
    }
    let mut ledger = views.iter().filter(|view| view.team_id == grant.team_id);
    let rows = ledger
        .next()
        .map(|view| view.contributions.as_slice())
        .unwrap_or_default();
    let drafted = drafted(grant, false, parts);
    let fits = request
        .work
        .as_deref()
        .is_some_and(|spec| drafted.limit.admits(rows, spec));
    if !fits {
        return protected();
    }
    Ok(Draft::Open(drafted))
}

impl Drafted {
    /// Whether the grant belongs to no step of a shared plan.
    fn stepless(&self) -> bool {
        work_group(&self.grant.team_id).is_some()
    }

    /// Whether a stored grant still allows its work.
    fn holds(&self, epoch: NonZeroU64, now: Timestamp) -> bool {
        let grant = &self.grant;
        !grant.revoked
            && grant.expires_at > now
            && grant.issuer == peer_at(epoch, &self.issuer)
            && grant.recipient == peer_at(epoch, &self.recipient)
    }

    /// None if the recipient has no model.
    fn preview(&self) -> Option<AssistantGrantPreview> {
        let grant = &self.grant;
        let terms = grant.work.as_ref()?;
        let route = self.recipient.model_route.as_ref()?;
        let planned = !self.stepless();
        Some(AssistantGrantPreview {
            group: self.group.clone(),
            issuer: grant.issuer.instance.key.instance_id.clone(),
            recipient: grant.recipient.instance.key.instance_id.clone(),
            kind: terms.kind,
            brief: self.brief.clone(),
            project: planned.then(|| grant.project.clone()),
            plan: planned.then(|| grant.plan_id.as_str().to_owned()),
            plan_revision: planned.then(|| grant.plan_revision.value()),
            step: planned.then(|| grant.step.as_str().to_owned()),
            // The limit of each artifact is its exact size.
            shared: grant
                .artifacts()
                .map(|artifact| AssistantSharedItem {
                    digest: artifact.digest,
                    bytes: Some(artifact.max_bytes.get()),
                })
                .collect(),
            max_tokens: terms.max_tokens,
            wall_secs: terms.wall_secs,
            expires_at: grant.expires_at,
            recipient_provider: route.provider.as_str().to_owned(),
            recipient_model: route.model.as_str().to_owned(),
        })
    }
}

/// The stored form of a request under this grant. None if it names another
/// kind, recipient or set of artifacts than the owner approved.
pub(super) fn assignment(granted: &PeerReadGrant, change: &Change) -> Option<ContributionRequest> {
    let Change::RequestContribution {
        request_id,
        grant_revision,
        recipient,
        kind,
        spec,
        ..
    } = change
    else {
        return None;
    };
    let terms = granted.work.as_ref()?;
    let approved = terms.kind == *kind
        && granted.recipient.instance.key.instance_id == *recipient
        && spec.artifacts.len() == granted.artifacts().count()
        && granted
            .artifacts()
            .all(|artifact| spec.artifacts.contains(&artifact.digest));
    if !approved {
        return None;
    }
    let work = ContributionSpec {
        request_id: request_id.clone(),
        kind: *kind,
        return_schema: ReturnSchema::FindingsV1,
        brief: spec.brief.clone(),
        criteria: spec.criteria.clone(),
        dependencies: spec.dependencies.clone(),
        // The order and the byte limits are those of the grant.
        artifacts: terms.artifacts.clone(),
        max_tokens: spec.max_tokens,
        wall_secs: spec.wall_secs,
        deadline: spec.deadline,
    };
    Some(ContributionRequest {
        grant_revision: *grant_revision,
        ..ContributionRequest::for_grant(granted, Some(Box::new(work)))
    })
}

/// The one trusted project with this key. A project with its own memory is no
/// place for a team.
pub(super) fn project_root(home: &Path, key: &str) -> Option<PathBuf> {
    let store = TrustStore::load(home).ok()?;
    let mut matching = store
        .records()
        .iter()
        .filter(|row| project_key(&row.canonical_root) == key);
    let root = matching.next()?.canonical_root.clone();
    (matching.next().is_none()
        && project_trust_status(home, &root).ok() == Some(TrustStatus::Trusted)
        && crate::runtime_entry::refuse_isolated(home, &root, "Team plans").is_ok())
    .then_some(root)
}

/// Whether the last recorded step of the team was exactly this change.
fn resulted(team: &Team, change: &Change) -> bool {
    let reassigned = team.coordinator_since == team.revision;
    match change {
        Change::UpdateGroup { content, .. } => {
            !team.archived && !reassigned && team.content == **content
        }
        Change::ReassignCoordinator { coordinator, .. } => {
            !team.archived && reassigned && team.content.coordinator == *coordinator
        }
        Change::ArchiveGroup { .. } => team.archived,
        _ => false,
    }
}

/// The new coordinator has to be current. The other members do not, so that a
/// team can move on after its coordinator was retired.
fn only_member(
    content: &AssistantGroupContent,
    coordinator: &AssistantInstanceId,
) -> Option<AssistantGroupContent> {
    let member = content
        .members
        .iter()
        .find(|member| member.instance == *coordinator)?;
    Some(AssistantGroupContent {
        members: vec![member.clone()],
        ..content.clone()
    })
}

/// The members that a group change depends on. Archiving needs none.
fn subject(book: &Book, change: &Change) -> Option<AssistantGroupContent> {
    match change {
        Change::CreateGroup { content, .. } | Change::UpdateGroup { content, .. } => {
            Some((**content).clone())
        }
        Change::ReassignCoordinator {
            id, coordinator, ..
        } => only_member(&book.team(id)?.content, coordinator),
        _ => None,
    }
}

/// Perform a decided group change. Ledgers and receipts are never touched.
///
/// Proposals stay stored as well. Those that do not fit the changed team any
/// more are void, see `planning::holds`.
pub(super) fn advance(book: &mut Book, change: &Change) -> Result<(), HostError> {
    let id = match change {
        Change::CreateGroup { id, content } => {
            book.groups.push(Team {
                id: id.clone(),
                revision: NonZeroU64::MIN,
                content: (**content).clone(),
                archived: false,
                coordinator_since: NonZeroU64::MIN,
            });
            return Ok(());
        }
        Change::UpdateGroup { id, .. }
        | Change::ReassignCoordinator { id, .. }
        | Change::ArchiveGroup { id, .. } => id,
        _ => return Err(HostError::Revoked),
    };
    let team = book
        .groups
        .iter_mut()
        .find(|team| team.id == *id)
        .ok_or(HostError::Revoked)?;
    team.revision = team.revision.checked_add(1).ok_or_else(invalid)?;
    match change {
        Change::UpdateGroup { content, .. } => team.content = (**content).clone(),
        Change::ReassignCoordinator { coordinator, .. } => {
            team.content.coordinator = coordinator.clone();
            team.coordinator_since = team.revision;
        }
        _ => team.archived = true,
    }
    Ok(())
}

/// One authenticated owner on this coordinator. The caller holds the current
/// membership and epoch while it is used.
pub(super) struct Owner<'a> {
    pub(super) home: &'a Path,
    remote_dir: &'a Path,
    pub(super) profile: &'a str,
    identity: (u64, u64),
    pub(super) scope: &'a AssistantScope,
    node: &'a NodeId,
    key: &'a [u8; 32],
    pub(super) epoch: NonZeroU64,
}

impl<'a> Owner<'a> {
    /// The owner behind one mounted instance.
    pub(super) fn hosted(
        home: &'a Path,
        remote_dir: &'a Path,
        profile: &'a str,
        identity: (u64, u64),
        instance: &'a AssistantInstanceRef,
    ) -> Self {
        Self {
            home,
            remote_dir,
            profile,
            identity,
            scope: &instance.key.scope,
            node: &instance.coordinator.node,
            key: &instance.coordinator.key_fingerprint,
            epoch: instance.coordinator.epoch,
        }
    }

    pub(super) fn local(
        home: &'a Path,
        target: &'a Target,
        record: &'a PersonalUiaRecord,
        epoch: NonZeroU64,
    ) -> Result<Self, HostError> {
        Ok(Self {
            home,
            remote_dir: target.remote_dir(),
            profile: target.profile_name(),
            identity: target.directory_identity()?,
            scope: &record.instance.scope,
            node: &record.coordinator_node,
            key: &record.coordinator_key,
            epoch,
        })
    }

    pub(super) fn root(&self, create: bool) -> Result<Option<(File, PathBuf)>, HostError> {
        owner_root(self.remote_dir, self.identity, self.scope, create).map_err(host_error)
    }

    pub(super) fn book(&self) -> Result<Book, HostError> {
        match self.root(false)? {
            Some((directory, _)) => read_book(&directory, self.scope),
            None => Ok(Book::empty(self.scope)),
        }
    }

    fn remote(&self) -> Result<File, HostError> {
        let remote = open_private(self.remote_dir)?;
        if identity(&remote)? != self.identity {
            return Err(HostError::Revoked);
        }
        Ok(remote)
    }

    pub(super) fn catalog(&self) -> Result<PersonalUiaCatalog, HostError> {
        let state = open_team_directory(&self.remote()?, STORE)?;
        PersonalUiaCatalog::from_directory(open_team_directory(&state, "catalog")?)
    }

    /// The records of all members, or None if one is not a current assistant
    /// of this owner here. The catalog itself does not know its custody.
    pub(super) fn members(
        &self,
        content: &AssistantGroupContent,
    ) -> Result<Option<Vec<PersonalUiaRecord>>, HostError> {
        self.assistants(content.members.iter().map(|member| &member.instance))
    }

    /// As [`Self::members`], for these assistants in their order.
    pub(super) fn assistants<'b>(
        &self,
        instances: impl Iterator<Item = &'b AssistantInstanceId>,
    ) -> Result<Option<Vec<PersonalUiaRecord>>, HostError> {
        let profile = load_profile(&self.remote()?)?;
        let catalog = self.catalog()?;
        let mut records = Vec::new();
        for instance in instances {
            let key = AssistantInstanceKey {
                scope: self.scope.clone(),
                instance_id: instance.clone(),
            };
            if profile.slot(&key).is_none() {
                return Ok(None);
            }
            match catalog.read(&key)? {
                Some(record)
                    if record.coordinator_node == *self.node
                        && record.coordinator_key == *self.key
                        && record.lifecycle.visible_at(self.epoch)
                        && hosted_here(self.home, &record) =>
                {
                    records.push(record);
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(records))
    }

    /// None if no grant was ever given.
    pub(super) fn ledger(&self) -> Result<Option<TeamContributionStore>, HostError> {
        let Some((root, path)) = self.root(false)? else {
            return Ok(None);
        };
        let directory = match open_team_directory(&root, "ledger") {
            Ok(directory) => directory,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(invalid()),
        };
        let path = path.join("ledger");
        require_pinned(&directory, &path).map_err(host_error)?;
        TeamContributionStore::open_existing(&path)
            .map(Some)
            .map_err(host_error)
    }

    /// The private plan for work without a plan step, created on first use.
    fn working_plan(&self) -> Result<(FilePlanStore, RevisionId), HostError> {
        owner_plan(self.remote_dir, self.identity, self.scope, &WORKING).map_err(host_error)
    }

    /// Where the worker of this request runs. Work without a plan step belongs
    /// to no project.
    fn work_root(&self, request: &ContributionRequest) -> Option<PathBuf> {
        if work_pair(&request.team_id, &request.project).ok()? {
            Some(self.remote_dir.to_owned())
        } else {
            project_root(self.home, &request.project)
        }
    }

    /// The existing plan behind this request.
    fn work_plans(&self, request: &ContributionRequest) -> Option<FilePlanStore> {
        let project = &request.project;
        if work_pair(&request.team_id, project).ok()? {
            let owner = owner_digest(self.scope).ok()?;
            return (work_owner(project) == Some(owner))
                .then(|| open_private_plan(self.home, self.profile, owner, &WORKING).ok())
                .flatten();
        }
        let root = project_root(self.home, project)?;
        open_plan_at(self.home, self.profile, &root, project).ok()
    }

    pub(super) fn views(&self, now: Timestamp) -> Result<Vec<TeamLedgerView>, HostError> {
        match self.ledger()? {
            Some(store) => store.ledgers(self.scope, now).map_err(host_error),
            None => Ok(Vec::new()),
        }
    }

    pub(super) fn rows(
        &self,
        book: &Book,
        now: Timestamp,
        writable: bool,
    ) -> Result<Rows, HostError> {
        let views = self.views(now)?;
        let catalog = self.catalog()?;
        let mut rows = Rows::build(book, &views, now, writable, &|row| {
            self.blocked(&catalog, row)
                .or_else(|| waiting_reason(row, now))
        });
        planning::fill(self, book, &views, now, &mut rows)?;
        (rows.requests, rows.wishes) = requests::listed(self, &views, now).ok().unzip();
        Ok(rows)
    }

    fn blocked(&self, catalog: &PersonalUiaCatalog, row: &TeamContributionRow) -> Option<Blocked> {
        let request = &row.receipt.request;
        let peers = [&request.issuer, &request.recipient];
        let record = |key: &AssistantInstanceKey| catalog.read(key).ok().flatten();
        let accepted = continues_later(row);
        blocked_reason(
            row.approval,
            &|| {
                peers.iter().all(|peer| {
                    let named = peer.instance.coordinator.epoch;
                    (named == self.epoch || (accepted && named < self.epoch))
                        && record(&peer.instance.key).is_some_and(|record| {
                            record.is_active()
                                && record.lifecycle.visible_at(named)
                                && matches_record(peer, &record)
                                && hosted_here(self.home, &record)
                        })
                })
            },
            // An unreadable state is never reported as open.
            &|| {
                peers.iter().all(|peer| {
                    record(&peer.instance.key)
                        .is_some_and(|record| catalog.require_new_work(&record).is_ok())
                })
            },
        )
    }

    fn decide(
        &self,
        book: &Book,
        rows: &Rows,
        change: &Change,
        now: Timestamp,
    ) -> Result<Decision, HostError> {
        decide(book, rows, change, now, &|content| {
            Ok(self.members(content)?.is_some())
        })
    }

    /// Save one decided group change while its members stay as they are.
    fn save_group(
        &self,
        locked: &mut Locked<'_>,
        change: &Change,
        live: &dyn Fn() -> bool,
    ) -> Result<(), HostError> {
        let mut book = locked.book.clone();
        advance(&mut book, change)?;
        match subject(&locked.book, change) {
            Some(content) => {
                let records = self.members(&content)?.ok_or(HostError::Revoked)?;
                let records: Vec<&PersonalUiaRecord> = records.iter().collect();
                self.catalog()?
                    .with_exact_records(&records, || locked.save(&book, live))?;
            }
            None => locked.save(&book, live)?,
        }
        locked.book = book;
        Ok(())
    }

    /// Binds a local confirmation to the change, the present team and the
    /// exact records of the members it depends on.
    fn confirmation(&self, book: &Book, change: &Change) -> Result<ContentDigest, HostError> {
        let records = match subject(book, change) {
            Some(content) => self.members(&content)?,
            None => None,
        };
        digest(&(
            "harw.team.group.review/v1",
            self.scope,
            self.epoch,
            change,
            team_of(book, change),
            records,
        ))
    }

    fn change(&self, change: &Change, confirm: Option<&str>) -> Result<Value, HostError> {
        let root = self.root(false)?;
        let book = match &root {
            Some((directory, _)) => read_book(directory, self.scope)?,
            None => Book::empty(self.scope),
        };
        let rows = Rows::default();
        let present = team_of(&book, change);
        match self.decide(&book, &rows, change, Timestamp::now())? {
            Decision::Ready => {}
            Decision::Done if confirm.is_some() => {
                return Ok(json!({
                    "state": "unchanged", "team": present, "rights_granted": false,
                }));
            }
            Decision::Done => return Err(conflict(present.map(|team| team.revision.get()))),
            Decision::Conflict(revision) => return Err(conflict(revision)),
            Decision::Protected => {
                return Err(HostError::Denied(match present {
                    None => format!(
                        "The team cannot be created. Its deadline must be ahead, every member must be a current assistant of this profile, and at most {MAX_GROUPS} teams are kept."
                    ),
                    Some(team) => format!(
                        "This change is refused. The team is at revision {}. An archived team cannot be changed. The deadline must be ahead, every member must be a current assistant of this profile, and only `reassign` can choose another coordinator.",
                        team.revision
                    ),
                }));
            }
        }
        let review = self.confirmation(&book, change)?;
        if !confirmed(confirm, review)? {
            return Ok(json!({
                "state": "preview", "change": change, "team": present,
                "rights_granted": false, "confirmation": review,
            }));
        }
        // Without a directory only `create` can get this far.
        let (directory, _) = match root {
            Some(root) => root,
            None => self.root(true)?.ok_or_else(invalid)?,
        };
        let mut locked = Locked::open(&directory, self.scope, true)?;
        if self.confirmation(&locked.book, change)? != review
            || self.decide(&locked.book, &rows, change, Timestamp::now())? != Decision::Ready
        {
            return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
        }
        self.save_group(&mut locked, change, &|| true)?;
        Ok(json!({
            "state": "applied", "team": team_of(&locked.book, change), "rights_granted": false,
        }))
    }

    fn list(&self, archived: bool) -> Result<Value, HostError> {
        let book = self.book()?;
        let rows = self.rows(&book, Timestamp::now(), false)?;
        let teams: Vec<Value> = rows
            .groups
            .iter()
            .filter(|group| archived || !group.archived)
            .map(|group| described(&book, group))
            .collect();
        let unnamed: Vec<&String> = rows
            .ledger_teams
            .iter()
            .filter(|id| book.team(id.as_str()).is_none())
            .collect();
        Ok(json!({ "teams": teams, "teams_without_group": unnamed }))
    }

    fn show(&self, id: &str) -> Result<Value, HostError> {
        let book = self.book()?;
        let rows = self.rows(&book, Timestamp::now(), false)?;
        let group = rows
            .groups
            .iter()
            .find(|group| group.id == id)
            .ok_or_else(|| HostError::Denied("There is no team with this name.".into()))?;
        let grants: Vec<_> = rows
            .grants
            .iter()
            .filter(|row| row.group.as_deref() == Some(id))
            .collect();
        let contributions: Vec<_> = rows
            .contributions
            .iter()
            .filter(|row| row.group.as_deref() == Some(id))
            .collect();
        Ok(json!({
            "team": described(&book, group), "grants": grants, "contributions": contributions,
        }))
    }
}

fn team_of<'a>(book: &'a Book, change: &Change) -> Option<&'a Team> {
    match change {
        Change::CreateGroup { id, .. }
        | Change::UpdateGroup { id, .. }
        | Change::ReassignCoordinator { id, .. }
        | Change::ArchiveGroup { id, .. } => book.team(id),
        _ => None,
    }
}

fn described(book: &Book, group: &AssistantGroup) -> Value {
    let mut value = json!(group);
    value["coordinator_since"] = json!(book.team(&group.id).map(|team| team.coordinator_since));
    value
}

fn conflict(revision: Option<u64>) -> HostError {
    HostError::Denied(match revision {
        Some(revision) => {
            format!("The team is now at revision {revision}. Read it before changing it.")
        }
        None => "There is no team with this name.".into(),
    })
}

pub(super) fn confirmed(given: Option<&str>, expected: ContentDigest) -> Result<bool, HostError> {
    match given {
        None => Ok(false),
        Some(code) if code == expected.to_string() => Ok(true),
        Some(_) => Err(HostError::Denied(INVALID_CONFIRMATION.into())),
    }
}

fn group_change(command: GroupCommand) -> Result<(Change, Option<String>), String> {
    let (change, confirm) = match command {
        GroupCommand::Create { id, spec, confirm } => {
            let content = Box::new(read_spec(&spec)?);
            (Change::CreateGroup { id, content }, confirm)
        }
        GroupCommand::Update {
            id,
            expected,
            spec,
            confirm,
        } => {
            let change = Change::UpdateGroup {
                id,
                expected: expected.get(),
                content: Box::new(read_spec(&spec)?),
            };
            (change, confirm)
        }
        GroupCommand::Reassign {
            id,
            expected,
            coordinator,
            confirm,
        } => {
            let change = Change::ReassignCoordinator {
                id,
                expected: expected.get(),
                coordinator: AssistantInstanceId::parse(&coordinator)
                    .map_err(|_| "Invalid coordinator.")?,
            };
            (change, confirm)
        }
        GroupCommand::Archive {
            id,
            expected,
            confirm,
        } => {
            let expected = expected.get();
            (Change::ArchiveGroup { id, expected }, confirm)
        }
        GroupCommand::List { .. } | GroupCommand::Show { .. } => {
            return Err("This command changes nothing.".into());
        }
    };
    change
        .validate()
        .map_err(|_| "The team name or its specification is invalid.")?;
    Ok((change, confirm))
}

enum Operation {
    List(bool),
    Show(String),
    Change(Change, Option<String>),
}

pub(super) fn execute(
    global: &GlobalArgs,
    home: &Path,
    profile: &str,
    device: &DeviceId,
    args: GroupArgs,
) -> Result<(), String> {
    let operation = match args.command {
        GroupCommand::List { archived } => Operation::List(archived),
        GroupCommand::Show { id } => Operation::Show(id),
        command => {
            let (change, confirm) = group_change(command)?;
            Operation::Change(change, confirm)
        }
    };
    let target = open_target(home, profile, device, args.instance.as_deref())?;
    let output = target
        .with_current_catalog(|_, record| {
            let records = RecordStore::new(&target.remote_dir().join("host"));
            let epoch = records.durable_epoch()?;
            with_team_epoch(target.remote_dir(), &records, epoch, false, || {
                let owner = Owner::local(home, &target, record, epoch)?;
                match &operation {
                    Operation::List(archived) => owner.list(*archived),
                    Operation::Show(id) => owner.show(id),
                    Operation::Change(change, confirm) => owner.change(change, confirm.as_deref()),
                }
            })
        })
        .map_err(message)?;
    print(global, output)
}

pub(super) fn share(
    global: &GlobalArgs,
    home: &Path,
    profile: &str,
    device: &DeviceId,
    args: ShareArgs,
) -> Result<(), String> {
    let target = open_target(home, profile, device, Some(&args.instance))?;
    let output = match args.access {
        Access::Off => withdraw(home, &target, &args),
        Access::Read | Access::Manage => release(home, &target, &args),
    }
    .map_err(message)?;
    print(global, output)
}

pub(super) fn open_target(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    instance: Option<&str>,
) -> Result<Target, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(home, device, instance))?;
    if target.profile_name() != profile {
        return Err("The local gateway profile changed.".into());
    }
    Ok(target)
}

pub(super) fn print(global: &GlobalArgs, output: Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text, output)
}

pub(super) fn message(error: HostError) -> String {
    match error {
        HostError::Denied(text) | HostError::Busy(text) | HostError::Storage(text) => text,
        other => other.to_string(),
    }
}

/// The release ends with the grant of the device and is never renewed.
fn release(home: &Path, target: &Target, args: &ShareArgs) -> Result<Value, HostError> {
    target.with_current_work_directory_at_live_epoch(|directory, _, record, epoch| {
        let grant = target.current_send_grant()?;
        if !grant.capabilities.contains(&AssistantCapability::Discover) {
            return Err(HostError::Revoked);
        }
        let source = Source {
            home: home.to_owned(),
            remote: target.remote_dir().to_owned(),
            profile: target.profile_name().to_owned(),
            identity: target.directory_identity()?,
            instance: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: record.coordinator_node.clone(),
                    key_fingerprint: record.coordinator_key,
                    epoch,
                },
            },
            directory: Arc::new(directory.try_clone()?),
        };
        let visit = Visit {
            source: &source,
            record,
            member: target.member(),
            revision: grant.revision,
            expires_at: grant.expires_at,
        };
        target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
            visit.current()?;
            let owner = visit.owner();
            let binding = visit.binding()?;
            let next = |book: &Book| -> Result<(NonZeroU64, ContentDigest), HostError> {
                let revision = book
                    .sharing_revision
                    .checked_add(1)
                    .and_then(NonZeroU64::new)
                    .ok_or_else(invalid)?;
                let review = digest(&(
                    "harw.team.cooperation.grant/v2",
                    binding,
                    revision,
                    args.access,
                ))?;
                Ok((revision, review))
            };
            let (revision, review) = next(&owner.book()?)?;
            let applied = confirmed(args.confirm.as_deref(), review)?;
            if applied {
                let (root, _) = owner.root(true)?.ok_or_else(invalid)?;
                let locked = Locked::open(&root, owner.scope, true)?;
                if next(&locked.book)?.1 != review {
                    return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
                }
                let mut book = locked.book.clone();
                let now = Timestamp::now();
                let own = Share {
                    device: visit.member.device.clone(),
                    instance: record.instance.instance_id.clone(),
                    binding,
                    expires_at: grant.expires_at,
                    revision,
                    writable: args.access == Access::Manage,
                    creates: args.access == Access::Manage,
                };
                book.sharing.retain(|row| {
                    row.expires_at > now
                        && (row.device != own.device || row.instance != own.instance)
                });
                if book.sharing.len() >= MAX_SHARES {
                    return Err(HostError::Busy("Too many devices have a release.".into()));
                }
                book.sharing.push(own);
                book.sharing_revision = revision.get();
                locked.save(&book, &|| visit.current().is_ok())?;
            }
            let until_revoked = grant.expires_at == UNTIL_REVOKED;
            Ok(json!({
                "state": if applied { "applied" } else { "preview" },
                "device": visit.member.device,
                "instance": record.instance.instance_id,
                "access": args.access,
                "sharing_revision": revision,
                "expires_at": (!until_revoked).then_some(grant.expires_at),
                "until_revoked": until_revoked,
                // The teams belong to the owner, not to the one assistant.
                "disclosure": [
                    "teams", "members", "goals", "budgets", "grants", "contribution_states",
                    "contribution_results", "plan_steps", "step_evidence", "request_permissions",
                    "work_proposals",
                ],
                "changes": if args.access == Access::Manage {
                    json!([
                        "teams", "revoke_grant", "stop_contribution", "request_contribution",
                        "propose_steps", "link_evidence", "allow_requests",
                        "withdraw_requests", "create_grant", "accept_work_proposal",
                        "decline_work_proposal",
                    ])
                } else {
                    json!([])
                },
                "rights_granted": false,
                "confirmation": (!applied).then_some(review),
            }))
        })
    })
}

/// Withdrawal remains possible after the grant of the device is gone.
fn withdraw(home: &Path, target: &Target, args: &ShareArgs) -> Result<Value, HostError> {
    target.with_current_work_directory_at_live_epoch(|_, _, record, epoch| {
        let owner = Owner::local(home, target, record, epoch)?;
        let device = &target.member().device;
        let instance = &record.instance.instance_id;
        let own = |row: &Share| row.device == *device && row.instance == *instance;
        let report = |state: &str, review: Option<ContentDigest>| {
            json!({
                "state": state, "device": device, "instance": instance,
                "access": args.access, "confirmation": review,
            })
        };
        let Some((root, _)) = owner.root(false)? else {
            return Ok(report("unchanged", None));
        };
        let book = read_book(&root, owner.scope)?;
        if !book.sharing.iter().any(own) {
            return Ok(report("unchanged", None));
        }
        let review = |book: &Book| {
            digest(&(
                "harw.team.cooperation.withdraw/v1",
                owner.scope,
                device,
                instance,
                book.sharing_revision,
            ))
        };
        let expected = review(&book)?;
        if !confirmed(args.confirm.as_deref(), expected)? {
            return Ok(report("preview", Some(expected)));
        }
        let locked = Locked::open(&root, owner.scope, true)?;
        if review(&locked.book)? != expected {
            return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
        }
        let mut book = locked.book.clone();
        book.sharing.retain(|row| !own(row));
        book.sharing_revision = book.sharing_revision.checked_add(1).ok_or_else(invalid)?;
        locked.save(&book, &|| true)?;
        Ok(report("applied", None))
    })
}

/// What the teams of the owner record about one assistant.
pub(crate) struct Involvement {
    pub(crate) teams: Vec<Membership>,
    pub(crate) releases: Vec<Release>,
}

/// One team that names the assistant as a member. It gives no right.
pub(crate) struct Membership {
    pub(crate) id: String,
    pub(crate) revision: NonZeroU64,
    pub(crate) role: AssistantGroupRole,
    pub(crate) coordinator: bool,
    pub(crate) archived: bool,
}

/// One device that reaches the teams over the assistant.
pub(crate) struct Release {
    pub(crate) device: DeviceId,
    pub(crate) revision: NonZeroU64,
    pub(crate) expires_at: Timestamp,
    pub(crate) writable: bool,
}

/// Every contribution of this owner on this gateway, read without a lock. The
/// caller has proven the owner's approving device.
pub(crate) fn contributions(
    source: &Source,
    now: Timestamp,
) -> Result<Vec<TeamContributionRow>, HostError> {
    Ok(mounted(source)
        .views(now)?
        .into_iter()
        .flat_map(|view| view.contributions)
        .collect())
}

/// The owner of a mounted instance.
pub(super) fn mounted(source: &Source) -> Owner<'_> {
    Owner::hosted(
        &source.home,
        &source.remote,
        &source.profile,
        source.identity,
        &source.instance,
    )
}

/// Whether a restart left this work of the instance without a worker. Work
/// that may have begun is never started again.
fn left_behind(row: &TeamContributionRow, instance: &AssistantInstanceRef) -> bool {
    let issuer = &row.receipt.request.issuer.instance;
    row.receipt.status == ContributionStatus::Admitted
        && continues_later(row)
        && issuer.key == instance.key
        && issuer.coordinator.epoch < instance.coordinator.epoch
}

/// Start the workers of accepted work that this assistant asked for before the
/// last restart. Each worker checks everything again and begins the work at
/// most once. The caller has proven the owner's approving device `device`.
pub(crate) fn resume(source: &Source, device: &DeviceId, now: Timestamp) -> Result<(), HostError> {
    // When the next worker may be started for the work with this ID.
    static TRIED: Mutex<BTreeMap<String, Timestamp>> = Mutex::new(BTreeMap::new());

    let owner = mounted(source);
    let Some(store) = owner.ledger()? else {
        return Ok(());
    };
    let catalog = owner.catalog()?;
    let views = store.ledgers(owner.scope, now).map_err(host_error)?;
    let rows = views
        .iter()
        .flat_map(|view| &view.contributions)
        .filter(|row| left_behind(row, &source.instance));
    for row in rows {
        let request = &row.receipt.request;
        let Some(work) = &row.work else {
            continue;
        };
        let mut tried = TRIED.lock().unwrap_or_else(PoisonError::into_inner);
        if tried.get(work.as_str()).is_some_and(|next| now < *next)
            || owner
                .blocked(&catalog, row)
                .or_else(|| waiting_reason(row, now))
                .is_some()
        {
            continue;
        }
        let root = match requested_asking(request) {
            Ok(None) => owner.work_root(request),
            Ok(Some(usage)) => requests::stands_for(&owner, &catalog, request, &usage, now)
                .then(|| source.remote.clone()),
            Err(_) => None,
        };
        let Some(root) = root else {
            continue;
        };
        let place = Launch {
            home: owner.home,
            remote_dir: owner.remote_dir,
            profile: owner.profile,
            device,
            project_root: &root,
        };
        let next = match launch(&place, &store, request) {
            // Another worker of the same work would only wait beside it.
            "started" => Timestamp::MAX,
            _ => now.checked_add(RESUME_PAUSE).unwrap_or(Timestamp::MAX),
        };
        tried.insert(work.as_str().to_owned(), next);
    }
    Ok(())
}

/// Read without a lock what names the assistant of this record. Archived teams
/// and expired releases are included, and nothing is created.
pub(crate) fn involving(
    target: &Target,
    record: &PersonalUiaRecord,
) -> Result<Involvement, HostError> {
    let scope = &record.instance.scope;
    let identity = target.directory_identity()?;
    let root = owner_root(target.remote_dir(), identity, scope, false);
    let book = match root.map_err(host_error)? {
        Some((directory, _)) => read_book(&directory, scope)?,
        None => Book::empty(scope),
    };
    Ok(book.involving(&record.instance.instance_id))
}

/// What this ledger can use of the limits of its team. None if it has no team.
/// Work for an archived team is refused, and so is a reserved ledger without
/// its team.
pub(super) fn team_limit(target: &Target, id: &str) -> Result<Option<TeamLimit>, HostError> {
    let scope = &target.record().instance.scope;
    let identity = target.directory_identity()?;
    let root = owner_root(target.remote_dir(), identity, scope, false).map_err(host_error)?;
    let book = match root {
        Some((directory, _)) => read_book(&directory, scope)?,
        None => Book::empty(scope),
    };
    match book.group_of(id) {
        Some(team) if team.archived => Err(HostError::Denied(
            "The team with this name is archived.".into(),
        )),
        Some(team) => {
            let views = match existing_ledger(target).map_err(host_error)? {
                Some(store) => store.ledgers(scope, Timestamp::now()).map_err(host_error)?,
                None => Vec::new(),
            };
            Ok(Some(limit_left(team, &book, &views, id)))
        }
        None if asking_group(id).is_some() || work_group(id).is_some() => Err(HostError::Revoked),
        None => Ok(None),
    }
}

pub(crate) type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

/// Answer one request of an enrolled device. The host calls this under its
/// ordered member, grant, epoch and catalog guards, so every further lock is
/// only tried. A device without a release is refused before anything is
/// created.
pub(crate) fn cooperate(
    source: &Source,
    admission: &AssistantAdmission,
    record: &PersonalUiaRecord,
    request: &Request,
    attached: &dyn Fn() -> bool,
) -> Result<Projection, HostError> {
    if source.instance != *admission.instance() {
        return Err(HostError::NotFound);
    }
    let visit = Visit {
        source,
        record,
        member: admission.member(),
        revision: admission.grant_revision(),
        expires_at: admission.expires_at(),
    };
    visit.execute(request, attached)
}

/// Work that can be admitted as soon as the owner confirms it.
struct Prepared {
    request: ContributionRequest,
    limit: TeamLimit,
    issuer: PersonalUiaRecord,
    recipient: PersonalUiaRecord,
    plans: FilePlanStore,
    storage: TeamStorage,
    /// Exactly what the recipient will receive.
    shared: Vec<AssistantSharedItem>,
}

/// What belongs to the decision about a request for work or for a grant. Only
/// a task for several assistants can have both kinds of parts.
#[derive(Default)]
struct Requested {
    prepared: Vec<Prepared>,
    /// The same request is stored, and its worker may be missing.
    stored: Vec<ContributionRequest>,
    /// The grant of `CreateGrant` or `AcceptWish`, whose review covers it.
    drafted: Option<Box<Drafted>>,
}

/// Whether the review of this change has to cover a whole new grant.
fn creates_grant(change: &Change) -> bool {
    matches!(
        change,
        Change::CreateGrant { .. } | Change::AcceptWish { .. }
    )
}

/// A written grant with everything that its use needs.
struct Granted {
    grant: PeerReadGrant,
    plans: FilePlanStore,
    storage: TeamStorage,
}

/// The authenticated owner for one confirmed grant and its artifacts. As with
/// [`HostedOwner`], the host already holds the membership and the epoch. It
/// can write exactly this grant, and neither admit nor settle any work.
struct GrantingOwner<'a> {
    catalog: &'a PersonalUiaCatalog,
    grant: &'a PeerReadGrant,
    records: [&'a PersonalUiaRecord; 2],
    plans: &'a FilePlanStore,
    live: &'a dyn Fn() -> bool,
}

impl TeamAuthority for GrantingOwner<'_> {
    fn with_current_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if grant != self.grant || !(self.live)() {
            return Err(TeamError::Denied);
        }
        let selection = TeamSelection::from(grant);
        self.catalog
            .with_exact_records(&self.records, || {
                self.plans
                    .with_exact_revision(&selection.plan, selection.revision, |plan| {
                        check_plan_step(plan, &selection, false)?;
                        operation(&SystemClock)
                    })
                    .map_err(|_| HostError::Revoked)
            })
            .map_err(|_| TeamError::Denied)?
    }

    fn with_current_peer<T>(
        &self,
        _: &ContributionRequest,
        _: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        Err(TeamError::Denied)
    }

    fn with_settling_owner<T>(
        &self,
        _: &PeerReadGrant,
        _: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        Err(TeamError::Denied)
    }

    fn with_running_peer<T>(
        &self,
        _: &ContributionRequest,
        _: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        Err(TeamError::Denied)
    }
}

/// Write the grant unless the ledger has it, then every artifact that is not
/// there yet. Repeating this has no second effect.
fn write_grant(
    authority: &GrantingOwner<'_>,
    storage: &TeamStorage,
    drafted: &Drafted,
) -> TeamResult<()> {
    let store = &storage.store;
    if !drafted.stored {
        store.replace_grant(authority, None, authority.grant)?;
    }
    let evidence = EvidenceDirectory::new(&storage.evidence)?;
    for (artifact, bytes) in &drafted.parts {
        if evidence.verify(artifact).is_err() {
            store.with_granted_artifact_checked(
                authority,
                authority.grant,
                &artifact.digest,
                |artifact, current| evidence.publish_bytes(artifact, bytes, current),
            )?;
        }
    }
    Ok(())
}

/// The authenticated owner for one submission. The host already holds the
/// membership and the epoch of the visit, so only the exact records and the
/// plan are pinned here. It can admit work, but neither change a grant nor
/// run anything.
struct HostedOwner<'a> {
    catalog: &'a PersonalUiaCatalog,
    work: &'a Prepared,
    live: &'a dyn Fn() -> bool,
}

impl TeamAuthority for HostedOwner<'_> {
    fn with_current_owner<T>(
        &self,
        _: &PeerReadGrant,
        _: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        Err(TeamError::Denied)
    }

    fn with_current_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        let work = self.work;
        if *request != work.request || !(self.live)() {
            return Err(TeamError::Denied);
        }
        let selection = TeamSelection::from(request);
        self.catalog
            .with_exact_records(&[&work.issuer, &work.recipient], || {
                work.plans
                    .with_exact_revision(&selection.plan, selection.revision, |plan| {
                        check_plan_step(plan, &selection, true)?;
                        operation(&SystemClock)
                    })
                    .map_err(|_| HostError::Revoked)
            })
            .map_err(|_| TeamError::Denied)?
    }

    fn with_running_peer<T>(
        &self,
        _: &ContributionRequest,
        _: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        Err(TeamError::Denied)
    }
}

struct Visit<'a> {
    source: &'a Source,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Visit<'_> {
    fn current(&self) -> Result<(), HostError> {
        let source = self.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || !hosted_here(&source.home, self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        source.current()?;
        require_delegate_owner(&source.remote, self.member)
    }

    fn owner(&self) -> Owner<'_> {
        mounted(self.source)
    }

    /// Neither the epoch nor the configuration revision is part of it, so a
    /// restart does not silently end a release. Each request checks both.
    fn binding(&self) -> Result<ContentDigest, HostError> {
        let (record, member) = (self.record, self.member);
        if record.instance.scope.user_id != member.user_id
            || record.instance.scope.tenant != member.tenant
            || member.key_fingerprint == [0; 32]
        {
            return Err(HostError::Revoked);
        }
        digest(&(
            "harw.team.cooperation.release/v3",
            &self.source.profile,
            self.source.identity,
            identity(&self.source.directory)?,
            &record.instance,
            &record.coordinator_node,
            record.coordinator_key,
            &record.definition,
            &member.device,
            &member.node,
            member.key_fingerprint,
            self.revision,
            self.expires_at,
        ))
    }

    fn release<'b>(&self, book: &'b Book, request: &Request) -> Result<&'b Share, HostError> {
        let binding = self.binding()?;
        book.sharing
            .iter()
            .find(|row| {
                row.device == self.member.device
                    && row.instance == self.record.instance.instance_id
                    && row.binding == binding
                    && row.expires_at == self.expires_at
                    && request
                        .sharing_revision
                        .is_none_or(|revision| row.revision == revision)
            })
            .ok_or(HostError::Revoked)
    }

    fn decide(
        &self,
        owner: &Owner<'_>,
        book: &Book,
        rows: &Rows,
        change: &Change,
        now: Timestamp,
    ) -> Result<(Decision, Requested), HostError> {
        let nothing = Requested::default();
        if let Change::CreateGrant { grant } = change {
            let views = owner.views(now)?;
            let terms = GrantTerms::from(&**grant);
            let (decision, drafted) = self.draft(owner, book, &views, &terms, now)?;
            return Ok((decision, Requested { drafted, ..nothing }));
        }
        if matches!(
            change,
            Change::AcceptWish { .. } | Change::DeclineWish { .. }
        ) {
            return self.decide_wish(owner, book, change, now);
        }
        if matches!(
            change,
            Change::AllowRequests { .. } | Change::WithdrawRequests { .. }
        ) {
            let decision = requests::decide(owner, book, self.record, change, now)?;
            return Ok((decision, nothing));
        }
        if matches!(
            change,
            Change::ProposeSteps { .. } | Change::LinkEvidence { .. }
        ) {
            // The team is asked for steps by its coordinator only.
            let foreign = matches!(change, Change::ProposeSteps { group, .. }
            if book.team(group).is_some_and(|team| {
                team.content.coordinator != self.record.instance.instance_id
            }));
            let decision = if foreign {
                Decision::Protected
            } else {
                planning::decide(owner, book, change, now)?
            };
            return Ok((decision, nothing));
        }
        if !matches!(
            change,
            Change::RequestContribution { .. } | Change::AssignTask { .. }
        ) {
            return Ok((owner.decide(book, rows, change, now)?, nothing));
        }
        let views = owner.views(now)?;
        let issuer = &self.record.instance.instance_id;
        let Parts { open, stored } = match requested_all(book, &views, change, issuer, now) {
            Ok(parts) => parts,
            Err(decision) => return Ok((decision, nothing)),
        };
        let mut prepared = Vec::with_capacity(open.len());
        for assignment in open {
            // One part that is not possible now holds back all of them.
            let Some(part) = self.prepare(owner, assignment)? else {
                return Ok((Decision::Protected, nothing));
            };
            prepared.push(part);
        }
        let decision = if prepared.is_empty() {
            Decision::Done
        } else {
            Decision::Ready
        };
        Ok((
            decision,
            Requested {
                prepared,
                stored,
                drafted: None,
            },
        ))
    }

    /// The grant for these terms over this assistant. `Done` comes with the one
    /// that the same request has already.
    fn draft(
        &self,
        owner: &Owner<'_>,
        book: &Book,
        views: &[TeamLedgerView],
        terms: &GrantTerms<'_>,
        now: Timestamp,
    ) -> Result<(Decision, Option<Box<Drafted>>), HostError> {
        let records = owner.assistants(std::iter::once(terms.recipient))?;
        let Some(recipient) = records.and_then(|records| records.into_iter().next()) else {
            return Ok((Decision::Protected, None));
        };
        let place = match (terms.step, book.team(terms.group)) {
            (Some(step), Some(team)) => {
                let issuer = peer_at(owner.epoch, self.record);
                let pair = (&issuer, &peer_at(owner.epoch, &recipient));
                planning::grant_step(owner, team, step, pair)?
            }
            _ => None,
        };
        let pair = (self.record, &recipient);
        Ok(
            match draft(book, views, terms, pair, owner.epoch, place, now)? {
                Draft::Settled(decision) => (decision, None),
                Draft::Unfit => (Decision::Protected, None),
                Draft::Stored(drafted) => (Decision::Done, Some(drafted)),
                Draft::Open(drafted) => (Decision::Ready, Some(drafted)),
            },
        )
    }

    /// A wish and the grant that its acceptance would use. The grant can exist
    /// already after an interrupted acceptance, which then goes on with it.
    fn decide_wish(
        &self,
        owner: &Owner<'_>,
        book: &Book,
        change: &Change,
        now: Timestamp,
    ) -> Result<(Decision, Requested), HostError> {
        let nothing = Requested::default();
        let views = owner.views(now)?;
        let (decision, wish) =
            requests::decide_wish(owner, book, self.record, change, &views, now)?;
        let Some(wish) = wish.filter(|_| matches!(change, Change::AcceptWish { .. })) else {
            return Ok((decision, nothing));
        };
        if decision == Decision::Done {
            let Some(request) = wish.accepted(&views) else {
                return Ok((decision, nothing));
            };
            let spec = request.work.as_deref();
            let brief = spec.map_or("", |spec| spec.brief.as_str());
            let (_, drafted) = self.draft(owner, book, &views, &wish.terms(brief), now)?;
            return Ok((
                decision,
                Requested {
                    drafted: drafted.filter(|drafted| drafted.stored),
                    stored: vec![request],
                    ..nothing
                },
            ));
        }
        let Some(brief) = wish.brief() else {
            return Ok((Decision::Protected, nothing));
        };
        let drafted = match self.draft(owner, book, &views, &wish.terms(brief), now)? {
            (Decision::Ready, Some(drafted)) => drafted,
            (Decision::Done, Some(drafted)) if drafted.holds(owner.epoch, now) => drafted,
            _ => return Ok((Decision::Protected, nothing)),
        };
        Ok((
            Decision::Ready,
            Requested {
                drafted: Some(drafted),
                ..nothing
            },
        ))
    }

    /// None if one of the assistants, the plan or an artifact does not allow
    /// the work now. Nothing is reserved.
    fn prepare(
        &self,
        owner: &Owner<'_>,
        assignment: Assignment,
    ) -> Result<Option<Prepared>, HostError> {
        let Assignment { request, limit, .. } = assignment;
        let catalog = owner.catalog()?;
        let current = |peer: &TeamPeer| -> Result<Option<PersonalUiaRecord>, HostError> {
            Ok(catalog.read(&peer.instance.key)?.filter(|record| {
                peer.instance.coordinator.epoch == owner.epoch
                    && record.is_active()
                    && matches_record(peer, record)
                    && hosted_here(owner.home, record)
                    && catalog.require_new_work(record).is_ok()
            }))
        };
        let (Some(issuer), Some(recipient)) =
            (current(&request.issuer)?, current(&request.recipient)?)
        else {
            return Ok(None);
        };
        if issuer != *self.record || recipient.model_route.is_none() {
            return Ok(None);
        }
        let Some(plans) = owner.work_plans(&request) else {
            return Ok(None);
        };
        let selection = TeamSelection::from(&request);
        let step = plans.with_exact_revision(&selection.plan, selection.revision, |plan| {
            check_plan_step(plan, &selection, true)
        });
        if !matches!(step, Ok(Ok(()))) {
            return Ok(None);
        }
        let Ok(storage) = owner_storage(owner.remote_dir, owner.identity, owner.scope, false)
        else {
            return Ok(None);
        };
        let Ok(items) = shared(&request, &storage) else {
            return Ok(None);
        };
        Ok(Some(Prepared {
            request,
            limit,
            issuer,
            recipient,
            plans,
            storage,
            shared: items
                .into_iter()
                .map(|item| AssistantSharedItem {
                    digest: item.digest,
                    bytes: Some(item.bytes),
                })
                .collect(),
        }))
    }

    /// The worker checks the grant, both assistants and the plan again. The
    /// state of the contribution shows whether it began.
    fn start_worker(&self, owner: &Owner<'_>, request: &ContributionRequest) {
        let (Ok(Some(store)), Some(root)) = (owner.ledger(), owner.work_root(request)) else {
            tracing::warn!("team contribution stays admitted without a worker");
            return;
        };
        launch(
            &Launch {
                home: owner.home,
                remote_dir: owner.remote_dir,
                profile: &self.source.profile,
                device: &self.member.device,
                project_root: &root,
            },
            &store,
            request,
        );
    }

    fn execute(
        &self,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || request.instance != self.source.instance
            || request.grant_revision != self.revision
            || request.definition != self.record.definition
            || request.config_revision != self.record.config_revision
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let owner = self.owner();
        let (directory, _) = owner.root(false)?.ok_or(HostError::Revoked)?;
        self.release(&read_book(&directory, owner.scope)?, request)?;
        let mut locked = Locked::open(&directory, owner.scope, request.action.writes())?;
        let share = self.release(&locked.book, request)?.clone();
        // The protocol has no answer to a change without the right to make it.
        let changes = matches!(
            request.action,
            Action::Preview { .. } | Action::Apply { .. }
        );
        if changes && !share.writable {
            return Err(HostError::Revoked);
        }
        let mut started = Instant::now();
        let mut now = Timestamp::now();
        let mut until = now
            .checked_add(SignedDuration::from_secs(ASSISTANT_DOMAIN_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let mut rows = owner.rows(&locked.book, now, share.writable)?;
        let mut snapshot = None;
        let result = if let Some(section) = rows.section(&request.action)? {
            snapshot = Some(rows.snapshot()?);
            section
        } else {
            match &request.action {
                // Confirmed before a release could create grants.
                Action::Preview { change } | Action::Apply { change, .. }
                    if creates_grant(change) && !share.creates =>
                {
                    Outcome::Protected {}
                }
                Action::Preview { change } => {
                    let (decision, work) = self.decide(&owner, &locked.book, &rows, change, now)?;
                    match decision {
                        Decision::Ready if creates_grant(change) => {
                            let drafted = work.drafted.ok_or(HostError::Revoked)?;
                            let review = grant_review(&share, change, &drafted, until)?;
                            match drafted.preview() {
                                Some(preview) => Outcome::GrantReview {
                                    review: review.to_hex().to_string(),
                                    review_until: until,
                                    preview: Box::new(preview),
                                },
                                None => Outcome::Protected {},
                            }
                        }
                        Decision::Ready => Outcome::Review {
                            review: review(&share, change, until)?.to_hex().to_string(),
                            review_until: until,
                            // All parts of a task share the same content.
                            shared: work
                                .prepared
                                .into_iter()
                                .next()
                                .map_or_else(Vec::new, |part| part.shared),
                            invalidated: planning::invalidated(&locked.book, &rows, change),
                        },
                        Decision::Done => Outcome::Conflict {
                            current_revision: rows.revision(change),
                        },
                        other => refused(other),
                    }
                }
                Action::Apply {
                    change,
                    review: given,
                    review_until,
                } => {
                    // Checked before anything about an earlier change is told.
                    // The review of a grant covers the grant itself, which has
                    // to be drafted again for that.
                    let decide = || self.decide(&owner, &locked.book, &rows, change, now);
                    let decided = if creates_grant(change) {
                        let (decision, work) = decide()?;
                        let same = match &work.drafted {
                            Some(drafted) => {
                                let expected = grant_review(&share, change, drafted, *review_until);
                                same_review(expected?, given)
                            }
                            None => false,
                        };
                        same.then_some((decision, work))
                    } else if reviewed(&share, change, *review_until, given)? {
                        Some(decide()?)
                    } else {
                        None
                    };
                    if let Some((decision, mut work)) = decided {
                        match decision {
                            Decision::Done => {
                                let missing = work.drafted.take().filter(|drafted| {
                                    matches!(change, Change::CreateGrant { .. })
                                        && drafted.holds(owner.epoch, now)
                                });
                                if let Some(drafted) = missing {
                                    let live = || attached() && self.current().is_ok();
                                    self.store_grant(&owner, &drafted, &live)?;
                                }
                                for request in &work.stored {
                                    self.start_worker(&owner, request);
                                }
                                rows.saved(change, true)?
                            }
                            Decision::Ready if now < *review_until && *review_until <= until => {
                                until = *review_until;
                                let live = || {
                                    attached()
                                        && self.current().is_ok()
                                        && fresh(started, now, until)
                                };
                                let written = if matches!(change, Change::AssignTask { .. }) {
                                    self.assign(&owner, &work, &live)?
                                } else if let Some(drafted) = work.drafted.take() {
                                    if matches!(change, Change::AcceptWish { .. }) {
                                        let accepted =
                                            self.accept(&owner, change, &drafted, now, &live)?;
                                        // Its worker is started below.
                                        work.stored.extend(accepted);
                                        work.stored.len()
                                    } else {
                                        let granted = self.store_grant(&owner, &drafted, &live)?;
                                        usize::from(granted.is_some())
                                    }
                                } else {
                                    let part = work.prepared.first();
                                    usize::from(self.write(
                                        &owner,
                                        &mut locked,
                                        &rows,
                                        change,
                                        part,
                                        &live,
                                    )?)
                                };
                                // The times of the finished work are not later
                                // than the check that reports them.
                                started = Instant::now();
                                now = Timestamp::now();
                                rows = owner.rows(&locked.book, now, share.writable)?;
                                rows.require_plan(change)?;
                                if written > 0 || !work.stored.is_empty() {
                                    // Only now, so that the answer still shows
                                    // the first revision of new work.
                                    let accepted = work.prepared.iter().take(written);
                                    for request in
                                        accepted.map(|part| &part.request).chain(&work.stored)
                                    {
                                        self.start_worker(&owner, request);
                                    }
                                    rows.saved(change, false)?
                                } else {
                                    Outcome::Conflict {
                                        current_revision: rows.revision(change),
                                    }
                                }
                            }
                            Decision::Ready => Outcome::Protected {},
                            other => refused(other),
                        }
                    } else {
                        Outcome::Protected {}
                    }
                }
                _ => return Err(HostError::Revoked),
            }
        };
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            sharing_revision: share.revision,
            checked_at: now,
            expires_at: until,
            writable: share.writable,
            snapshot,
            result,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        if !attached() || self.current().is_err() || !fresh(started, now, until) {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            source: self.source.clone(),
            member: self.member.clone(),
            record: self.record.clone(),
            book: digest(&locked.book)?,
            started,
            checked: now,
            until,
        };
        Ok((reply, Box::new(witness)))
    }

    /// False if the object changed in the meantime and nothing was written.
    fn write(
        &self,
        owner: &Owner<'_>,
        locked: &mut Locked<'_>,
        rows: &Rows,
        change: &Change,
        work: Option<&Prepared>,
        live: &dyn Fn() -> bool,
    ) -> Result<bool, HostError> {
        if let Some(work) = work {
            return self.submit(owner, work, live);
        }
        if matches!(
            change,
            Change::AllowRequests { .. } | Change::WithdrawRequests { .. }
        ) {
            return requests::write(owner, self.record, change, Timestamp::now(), live);
        }
        if matches!(change, Change::DeclineWish { .. }) {
            return requests::decline(owner, self.record, change, Timestamp::now(), live);
        }
        if matches!(
            change,
            Change::ProposeSteps { .. } | Change::LinkEvidence { .. }
        ) {
            let device = &self.member.device;
            return planning::write(owner, locked, change, device, Timestamp::now(), live);
        }
        let (id, expected, team) = match change {
            Change::RevokeGrant { id, expected } => {
                // The listed team can stand for a reserved ledger.
                (id, expected, rows.grant_ledgers.get(id))
            }
            Change::CancelContribution { id, expected } => (id, expected, rows.origins.get(id)),
            _ => return owner.save_group(locked, change, live).map(|()| true),
        };
        let store = owner.ledger()?.ok_or(HostError::Revoked)?;
        let handle = TeamHandle {
            owner: owner.scope,
            team_id: team.ok_or(HostError::Revoked)?,
            id: id.parse().map_err(|_| HostError::Revoked)?,
            expected: NonZeroU64::new(*expected).ok_or(HostError::Revoked)?,
        };
        let result = if matches!(change, Change::RevokeGrant { .. }) {
            store.revoke_grant(&handle, live).map(drop)
        } else {
            let actor = ApprovalActor::Operator {
                id: self.member.device.as_str().to_owned(),
            };
            store
                .stop_contribution(&handle, actor, &SystemClock, live)
                .map(drop)
        };
        match result {
            Ok(()) => Ok(true),
            Err(TeamError::Conflict) => Ok(false),
            Err(error) => Err(host_error(error)),
        }
    }

    /// Write the confirmed grant and its artifacts. None if the ledger or the
    /// plan moved on meanwhile and nothing was written.
    fn store_grant(
        &self,
        owner: &Owner<'_>,
        drafted: &Drafted,
        live: &dyn Fn() -> bool,
    ) -> Result<Option<Granted>, HostError> {
        let storage = owner_storage(owner.remote_dir, owner.identity, owner.scope, true)
            .map_err(host_error)?;
        let mut grant = drafted.grant.clone();
        let plans = if drafted.stepless() {
            let (plans, revision) = owner.working_plan()?;
            if !drafted.stored {
                grant.plan_revision = revision;
            }
            plans
        } else {
            let request = ContributionRequest::for_grant(&grant, None);
            owner.work_plans(&request).ok_or(HostError::Revoked)?
        };
        let catalog = owner.catalog()?;
        let authority = GrantingOwner {
            catalog: &catalog,
            grant: &grant,
            records: [&drafted.issuer, &drafted.recipient],
            plans: &plans,
            live,
        };
        match write_grant(&authority, &storage, drafted) {
            Ok(()) => Ok(Some(Granted {
                grant,
                plans,
                storage,
            })),
            Err(TeamError::Conflict | TeamError::Budget) => Ok(None),
            Err(error) => Err(host_error(error)),
        }
    }

    /// Write the grant of a wish and submit its one request. The wish stays
    /// locked until both are done. None if something moved on meanwhile and no
    /// work was accepted.
    fn accept(
        &self,
        owner: &Owner<'_>,
        change: &Change,
        drafted: &Drafted,
        now: Timestamp,
        live: &dyn Fn() -> bool,
    ) -> Result<Option<ContributionRequest>, HostError> {
        requests::accept(owner, self.record, change, now, &mut |request_id: &str| {
            let Some(granted) = self.store_grant(owner, drafted, live)? else {
                return Ok(None);
            };
            let request =
                requests::derived_request(&granted.grant, request_id.to_owned(), &drafted.brief);
            let work = Prepared {
                request: request.ok_or(HostError::Revoked)?,
                limit: drafted.limit,
                issuer: drafted.issuer.clone(),
                recipient: drafted.recipient.clone(),
                plans: granted.plans,
                storage: granted.storage,
                shared: Vec::new(),
            };
            Ok(self.submit(owner, &work, live)?.then_some(work.request))
        })
    }

    /// Admit the open parts of a task one after another and return how many
    /// were accepted. It ends at the first part that is not, and nothing is
    /// tried again. An error is only returned if it leaves nothing to report,
    /// because it must not hide the parts that were accepted before it.
    fn assign(
        &self,
        owner: &Owner<'_>,
        work: &Requested,
        live: &dyn Fn() -> bool,
    ) -> Result<usize, HostError> {
        for (accepted, part) in work.prepared.iter().enumerate() {
            match self.submit(owner, part, live) {
                Ok(true) => {}
                Err(error) if accepted == 0 && work.stored.is_empty() => return Err(error),
                Ok(false) | Err(_) => {
                    tracing::warn!("team task was not accepted for every assistant");
                    return Ok(accepted);
                }
            }
        }
        Ok(work.prepared.len())
    }

    /// Admit prepared work. The ledger decides again under its own lock.
    fn submit(
        &self,
        owner: &Owner<'_>,
        work: &Prepared,
        live: &dyn Fn() -> bool,
    ) -> Result<bool, HostError> {
        let catalog = owner.catalog()?;
        let authority = HostedOwner {
            catalog: &catalog,
            work,
            live,
        };
        // Only called while the authority holds the catalog lock.
        let open = || {
            [&work.issuer, &work.recipient]
                .iter()
                .all(|record| catalog.require_new_work(record).is_ok())
        };
        let submission = Submission {
            authority: &authority,
            storage: &work.storage,
            open: &open,
            limit: Some(work.limit),
        };
        match submit_contribution(&submission, &work.request) {
            Ok(_) => Ok(true),
            Err(TeamError::Conflict | TeamError::Budget) => Ok(false),
            Err(error) => Err(host_error(error)),
        }
    }
}

fn refused(decision: Decision) -> Outcome {
    match decision {
        Decision::Conflict(current_revision) => Outcome::Conflict { current_revision },
        _ => Outcome::Protected {},
    }
}

/// Lives only in this process. A restart advances the epoch, which voids every
/// earlier review anyway.
fn review_key() -> Result<&'static [u8; 32], HostError> {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    if let Some(key) = KEY.get() {
        return Ok(key);
    }
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|_| invalid())?;
    Ok(KEY.get_or_init(|| key))
}

fn review(share: &Share, change: &Change, until: Timestamp) -> Result<blake3::Hash, HostError> {
    let bytes = serde_json::to_vec(&(
        "harw.team.cooperation.review/v1",
        share.binding,
        share.revision,
        change,
        until,
    ))
    .map_err(|_| invalid())?;
    Ok(blake3::keyed_hash(review_key()?, &bytes))
}

/// As [`review`], for a change whose grant is the subject of the review. A
/// stored grant counts as it was written, so that a repeated request fits its
/// own review. The revision of the private plan is no term of the owner.
fn grant_review(
    share: &Share,
    change: &Change,
    drafted: &Drafted,
    until: Timestamp,
) -> Result<blake3::Hash, HostError> {
    let mut grant = PeerReadGrant {
        revision: NonZeroU64::MIN,
        revoked: false,
        ..drafted.grant.clone()
    };
    if drafted.stepless() {
        grant.plan_revision = RevisionId::new(0);
    }
    let bytes = serde_json::to_vec(&(
        "harw.team.cooperation.grant-review/v1",
        share.binding,
        share.revision,
        change,
        digest(&grant)?,
        &drafted.brief,
        &drafted.recipient.model_route,
        until,
    ))
    .map_err(|_| invalid())?;
    Ok(blake3::keyed_hash(review_key()?, &bytes))
}

fn reviewed(
    share: &Share,
    change: &Change,
    until: Timestamp,
    given: &str,
) -> Result<bool, HostError> {
    Ok(same_review(review(share, change, until)?, given))
}

/// The hashes are compared in constant time.
fn same_review(expected: blake3::Hash, given: &str) -> bool {
    blake3::Hash::from_hex(given).is_ok_and(|given| given == expected)
}

fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

struct Witness {
    source: Source,
    member: VerifiedUserMembership,
    record: PersonalUiaRecord,
    /// Covers the release of this device as well as the teams.
    book: ContentDigest,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    /// The ledgers are not compared, because a job may finish meanwhile.
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard rechecks membership, epoch, catalogue and
        // device rights. Keep the teams locked through the transmission.
        let source = &self.source;
        let scope = &source.instance.key.scope;
        let root = owner_root(&source.remote, source.identity, scope, false);
        let (directory, _) = root
            .map_err(|_| PortError::Revoked)?
            .ok_or(PortError::Revoked)?;
        let locked = Locked::open(&directory, scope, false).map_err(|_| PortError::Revoked)?;
        if digest(&locked.book).map_err(|_| PortError::Revoked)? != self.book
            || source.current().is_err()
            || !hosted_here(&source.home, &self.record)
            || require_delegate_owner(&source.remote, &self.member).is_err()
            || !fresh(self.started, self.checked, self.until)
        {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use clap::Parser as _;
    use harw_plan_bridge::team_contribution::{ContributionReceipt, TeamGrantRow, asking_team};
    use harw_types::{TenantId, WorkId};

    use super::*;
    use crate::personal_uia_team::requests::tests::record;

    pub(in crate::personal_uia_team) type TestResult<T = ()> =
        Result<T, Box<dyn std::error::Error>>;

    pub(in crate::personal_uia_team) fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    pub(in crate::personal_uia_team) fn revision(value: u64) -> TestResult<NonZeroU64> {
        Ok(NonZeroU64::new(value).ok_or("revision")?)
    }

    pub(in crate::personal_uia_team) fn scope() -> TestResult<AssistantScope> {
        Ok(AssistantScope {
            issuer: NodeId::try_from_str("owner")?,
            issuer_key_fingerprint: [1; 32],
            tenant: TenantId::try_from_str("tenant")?,
            user_id: "operator".into(),
        })
    }

    pub(in crate::personal_uia_team) fn content(
        coordinator: &str,
    ) -> TestResult<AssistantGroupContent> {
        Ok(serde_json::from_value(json!({
            "name": "Travel team",
            "members": [
                {"instance": "one", "role": "contributor"},
                {"instance": "two", "role": "reviewer"},
            ],
            "coordinator": coordinator,
            "goal": {"kind": "text", "text": "Plan the trip"},
            "budget": {"max_tokens": 1000, "wall_secs": 600},
            "deadline": at(5000)?,
        }))?)
    }

    fn create(id: &str) -> TestResult<Change> {
        Ok(Change::CreateGroup {
            id: id.into(),
            content: Box::new(content("one")?),
        })
    }

    pub(in crate::personal_uia_team) fn update(
        expected: u64,
        content: AssistantGroupContent,
    ) -> Change {
        Change::UpdateGroup {
            id: "travel".into(),
            expected,
            content: Box::new(content),
        }
    }

    pub(in crate::personal_uia_team) fn reassign(
        expected: u64,
        coordinator: &str,
    ) -> TestResult<Change> {
        Ok(Change::ReassignCoordinator {
            id: "travel".into(),
            expected,
            coordinator: AssistantInstanceId::parse(coordinator)?,
        })
    }

    pub(in crate::personal_uia_team) fn archive(expected: u64) -> Change {
        Change::ArchiveGroup {
            id: "travel".into(),
            expected,
        }
    }

    /// One team `travel` at revision 1.
    pub(in crate::personal_uia_team) fn book() -> TestResult<Book> {
        let mut book = Book::empty(&scope()?);
        advance(&mut book, &create("travel")?)?;
        Ok(book)
    }

    fn asked(book: &Book, rows: &Rows, change: &Change) -> TestResult<Decision> {
        Ok(decide(book, rows, change, at(10)?, &|_| Ok(true))?)
    }

    fn grant(team: &str, occurrence: u64, expires_at: i64) -> TestResult<PeerReadGrant> {
        let peer = |name: &str| -> TestResult<TeamPeer> {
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
        };
        Ok(PeerReadGrant {
            team_id: team.into(),
            project: "trip".into(),
            plan_id: PlanId::parse("p-1")?,
            plan_revision: RevisionId::new(4),
            step: TaskId::new("routes"),
            contribution_revision: NonZeroU64::MIN,
            occurrence: revision(occurrence)?,
            issuer: peer("one")?,
            recipient: peer("two")?,
            artifact: ApprovedArtifact {
                digest: ContentDigest::of(b"route"),
                max_bytes: NonZeroU32::new(8).ok_or("limit")?,
            },
            revision: NonZeroU64::MIN,
            expires_at: at(expires_at)?,
            team_bytes: revision(1000)?,
            revoked: false,
            work: None,
        })
    }

    /// The grant of `grant`, for a review of one further artifact.
    pub(in crate::personal_uia_team) fn review_grant(
        occurrence: u64,
        expires_at: i64,
    ) -> TestResult<PeerReadGrant> {
        Ok(PeerReadGrant {
            work: Some(WorkTerms {
                kind: AssistantContributionKind::Review,
                artifacts: vec![ApprovedArtifact {
                    digest: ContentDigest::of(b"map"),
                    max_bytes: NonZeroU32::new(8).ok_or("limit")?,
                }],
                max_tokens: revision(400)?,
                wall_secs: NonZeroU32::new(100).ok_or("wall")?,
            }),
            ..grant("travel", occurrence, expires_at)?
        })
    }

    /// The same review by another assistant.
    pub(in crate::personal_uia_team) fn review_by(
        recipient: &str,
        occurrence: u64,
    ) -> TestResult<PeerReadGrant> {
        let mut grant = review_grant(occurrence, 500)?;
        grant.recipient.instance.key.instance_id = AssistantInstanceId::parse(recipient)?;
        Ok(grant)
    }

    /// A request for the review of `review_grant`, with both artifacts.
    pub(in crate::personal_uia_team) fn ask(
        grant: &PeerReadGrant,
        changes: Value,
    ) -> TestResult<Change> {
        let mut spec = json!({
            "brief": "Compare both routes", "criteria": ["Times fit"],
            "artifacts": [ContentDigest::of(b"map"), ContentDigest::of(b"route")],
            "max_tokens": 400, "wall_secs": 100, "deadline": at(400)?,
        });
        for (name, value) in changes.as_object().ok_or("changes")? {
            spec[name] = value.clone();
        }
        let change: Change = serde_json::from_value(json!({
            "kind": "request_contribution", "request_id": "ask-1", "group": "travel",
            "grant": grant_row(grant.clone())?.id.to_string(), "grant_revision": 1,
            "recipient": grant.recipient.instance.key.instance_id,
            "contribution_kind": "review", "spec": spec,
        }))?;
        change.validate()?;
        Ok(change)
    }

    /// The row that `ask` creates under this grant.
    pub(in crate::personal_uia_team) fn requested_row(
        grant: &PeerReadGrant,
        change: &Change,
        status: ContributionStatus,
    ) -> TestResult<TeamContributionRow> {
        let mut row = work(grant, status, 1, Some(5))?;
        row.receipt.request = assignment(grant, change).ok_or("assignment")?;
        Ok(row)
    }

    pub(in crate::personal_uia_team) fn settled(
        book: &Book,
        view: TeamLedgerView,
        change: &Change,
    ) -> TestResult<Decision> {
        let one = AssistantInstanceId::parse("one")?;
        Ok(match requested(book, &[view], change, &one, at(10)?) {
            Asked::Settled(decision) => decision,
            Asked::Stored(_) => Decision::Done,
            Asked::Open(_) => Decision::Ready,
        })
    }

    pub(in crate::personal_uia_team) fn grant_row(
        grant: PeerReadGrant,
    ) -> TestResult<TeamGrantRow> {
        let id = digest(&(&grant.team_id, grant.occurrence))?;
        Ok(TeamGrantRow { id, grant })
    }

    fn work(
        grant: &PeerReadGrant,
        status: ContributionStatus,
        step: u64,
        updated_at: Option<i64>,
    ) -> TestResult<TeamContributionRow> {
        Ok(TeamContributionRow {
            id: contribution_handle(grant)?,
            revision: revision(step)?,
            receipt: ContributionReceipt {
                request: ContributionRequest::for_grant(grant, None),
                intent: ContentDigest::of(b"intent"),
                reserved_bytes: 8,
                status,
            },
            approval: ContributionApproval::Current,
            work: Some(WorkId::try_from_str("work:1")?),
            running: false,
            updated_at: updated_at.map(at).transpose()?,
            output: None,
            tokens: Some(0),
            wall_secs: None,
            open_dependencies: false,
        })
    }

    pub(in crate::personal_uia_team) fn view(
        team: &str,
        grants: Vec<TeamGrantRow>,
        contributions: Vec<TeamContributionRow>,
    ) -> TeamLedgerView {
        TeamLedgerView {
            team_id: team.into(),
            grants,
            contributions,
        }
    }

    pub(in crate::personal_uia_team) fn build(
        book: &Book,
        views: &[TeamLedgerView],
    ) -> TestResult<Rows> {
        Ok(Rows::build(book, views, at(100)?, true, &|_| None))
    }

    fn request(action: Action) -> TestResult<Request> {
        Ok(serde_json::from_value(json!({
            "instance": grant("travel", 1, 500)?.issuer.instance,
            "definition": {"id": "fixture", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 1, "grant_revision": 1, "sharing_revision": 1,
            "action": action,
        }))?)
    }

    fn private_directory() -> TestResult<(tempfile::TempDir, File)> {
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let directory = open_private(temp.path())?;
        Ok((temp, directory))
    }

    #[test]
    fn a_team_is_created_once_and_only_within_its_limits() -> TestResult {
        let rows = Rows::default();
        let empty = Book::empty(&scope()?);
        let change = create("travel")?;
        assert_eq!(asked(&empty, &rows, &change)?, Decision::Ready);
        assert_eq!(
            decide(&empty, &rows, &change, at(10)?, &|_| Ok(false))?,
            Decision::Protected
        );
        assert_eq!(
            decide(&empty, &rows, &change, at(5000)?, &|_| Ok(true))?,
            Decision::Protected
        );

        let mut book = book()?;
        assert_eq!(asked(&book, &rows, &change)?, Decision::Done);
        let other = Change::CreateGroup {
            id: "travel".into(),
            content: Box::new(content("two")?),
        };
        assert_eq!(asked(&book, &rows, &other)?, Decision::Conflict(Some(1)));
        for index in 1..MAX_GROUPS {
            advance(&mut book, &create(&format!("team-{index}"))?)?;
        }
        assert!(book.valid_for(&scope()?));
        assert_eq!(
            asked(&book, &rows, &create("one-more")?)?,
            Decision::Protected
        );
        advance(&mut book, &archive(1))?;
        assert_eq!(asked(&book, &rows, &change)?, Decision::Conflict(Some(2)));
        assert_eq!(
            asked(&book, &rows, &create("one-more")?)?,
            Decision::Protected
        );
        Ok(())
    }

    #[test]
    fn a_team_changes_only_from_its_exact_revision() -> TestResult {
        let rows = Rows::default();
        let mut book = book()?;
        let mut renamed = content("one")?;
        renamed.name = "Coast team".into();
        let change = update(1, renamed.clone());
        assert_eq!(asked(&book, &rows, &change)?, Decision::Ready);
        assert_eq!(
            asked(&book, &rows, &update(1, content("two")?))?,
            Decision::Protected
        );
        assert_eq!(
            asked(&book, &rows, &update(2, renamed.clone()))?,
            Decision::Conflict(Some(1))
        );
        assert_eq!(
            asked(&Book::empty(&scope()?), &rows, &change)?,
            Decision::Conflict(None)
        );
        assert_eq!(
            decide(&book, &rows, &change, at(5000)?, &|_| Ok(true))?,
            Decision::Protected
        );
        assert_eq!(
            decide(&book, &rows, &change, at(10)?, &|_| Ok(false))?,
            Decision::Protected
        );
        advance(&mut book, &change)?;
        assert_eq!(book.groups[0].revision.get(), 2);
        assert_eq!(asked(&book, &rows, &change)?, Decision::Done);
        assert_eq!(
            asked(&book, &rows, &update(1, content("one")?))?,
            Decision::Conflict(Some(2))
        );

        let change = archive(2);
        // A team can be archived after its members and its deadline are gone.
        assert_eq!(
            decide(&book, &rows, &change, at(9000)?, &|_| Ok(false))?,
            Decision::Ready
        );
        advance(&mut book, &change)?;
        assert_eq!(asked(&book, &rows, &change)?, Decision::Done);
        for change in [archive(3), update(3, renamed), reassign(3, "two")?] {
            assert_eq!(asked(&book, &rows, &change)?, Decision::Protected);
        }
        Ok(())
    }

    #[test]
    fn a_new_coordinator_starts_a_new_term_and_changes_nothing_else() -> TestResult {
        let rows = Rows::default();
        let mut book = book()?;
        for coordinator in ["one", "three"] {
            assert_eq!(
                asked(&book, &rows, &reassign(1, coordinator)?)?,
                Decision::Protected
            );
        }
        let change = reassign(1, "two")?;
        // Only the new coordinator has to be current.
        let only_two = |content: &AssistantGroupContent| -> Result<bool, HostError> {
            Ok(content
                .members
                .iter()
                .all(|member| member.instance.as_str() == "two"))
        };
        assert_eq!(
            decide(&book, &rows, &change, at(9000)?, &only_two)?,
            Decision::Ready
        );
        advance(&mut book, &change)?;
        assert!(
            book.groups[0]
                == Team {
                    id: "travel".into(),
                    revision: revision(2)?,
                    content: content("two")?,
                    archived: false,
                    coordinator_since: revision(2)?,
                }
        );
        assert_eq!(asked(&book, &rows, &change)?, Decision::Done);
        advance(&mut book, &update(2, content("two")?))?;
        assert_eq!(book.groups[0].coordinator_since.get(), 2);
        // The later update is not the result of a change of the coordinator.
        assert_eq!(
            asked(&book, &rows, &reassign(2, "two")?)?,
            Decision::Conflict(Some(3))
        );
        Ok(())
    }

    #[test]
    fn grants_and_work_are_only_ended_and_never_requested() -> TestResult {
        let book = book()?;
        let open = grant("travel", 1, 500)?;
        let ended = PeerReadGrant {
            revision: revision(2)?,
            revoked: true,
            ..grant("travel", 2, 500)?
        };
        let evidence = ArtifactRead {
            digest: ContentDigest::of(b"route"),
            bytes: 3,
        };
        let rows = build(
            &book,
            &[view(
                "travel",
                vec![grant_row(open.clone())?, grant_row(ended.clone())?],
                vec![
                    work(&open, ContributionStatus::Admitted, 1, Some(5))?,
                    work(
                        &ended,
                        ContributionStatus::Verified { evidence },
                        3,
                        Some(6),
                    )?,
                ],
            )],
        )?;
        let revoke = |row: &AssistantCooperationGrant, expected| Change::RevokeGrant {
            id: row.id.clone(),
            expected,
        };
        let [first, second] = rows.grants.as_slice() else {
            return Err("two grants".into());
        };
        assert!(first.can_revoke && !first.revoked && !second.can_revoke);
        for (change, decision) in [
            (revoke(first, 1), Decision::Ready),
            (revoke(first, 2), Decision::Conflict(Some(1))),
            (revoke(second, 1), Decision::Done),
            (revoke(second, 2), Decision::Protected),
        ] {
            assert_eq!(asked(&book, &rows, &change)?, decision);
        }

        let stop = |row: &AssistantContribution, expected| Change::CancelContribution {
            id: row.id.clone(),
            expected,
        };
        // The newest one is listed first.
        let [verified, admitted] = rows.contributions.as_slice() else {
            return Err("two contributions".into());
        };
        for (change, decision) in [
            (stop(admitted, 1), Decision::Ready),
            (stop(admitted, 2), Decision::Conflict(Some(1))),
            (stop(verified, 1), Decision::Conflict(Some(3))),
            (stop(verified, 2), Decision::Done),
            (stop(verified, 3), Decision::Protected),
        ] {
            assert_eq!(asked(&book, &rows, &change)?, decision);
        }
        let empty = Rows::default();
        for change in [revoke(first, 1), stop(admitted, 1)] {
            assert_eq!(asked(&book, &empty, &change)?, Decision::Conflict(None));
        }

        let ask: Change = serde_json::from_value(json!({
            "kind": "request_contribution", "request_id": "ask-1", "group": "travel",
            "grant": first.id, "grant_revision": 1, "recipient": "two",
            "contribution_kind": "verify_artifact",
            "spec": {
                "brief": "Compare both routes", "artifacts": [ContentDigest::of(b"route")],
                "max_tokens": 1, "wall_secs": 1, "deadline": at(5000)?,
            },
        }))?;
        ask.validate()?;
        assert_eq!(asked(&book, &rows, &ask)?, Decision::Protected);
        Ok(())
    }

    #[test]
    fn a_request_for_work_stays_within_its_grant_and_team() -> TestResult {
        let mut book = book()?;
        let granted = review_grant(1, 500)?;
        let listed = |grant: &PeerReadGrant, rows| -> TestResult<TeamLedgerView> {
            Ok(view("travel", vec![grant_row(grant.clone())?], rows))
        };
        let change = ask(&granted, json!({}))?;
        let decided = |book: &Book, grant: &PeerReadGrant, change: &Change| {
            settled(book, listed(grant, vec![])?, change)
        };
        assert_eq!(decided(&book, &granted, &change)?, Decision::Ready);
        // The pure decision on listed rows never allows it.
        let rows = build(&book, &[listed(&granted, vec![])?])?;
        assert_eq!(asked(&book, &rows, &change)?, Decision::Protected);
        assert_eq!(rows.revision(&change), None);
        assert!(rows.grants[0].kind == AssistantContributionKind::Review);
        assert_eq!(rows.grants[0].max_bytes, Some(16));
        let named: Vec<_> = rows.grants[0]
            .artifacts
            .iter()
            .map(|item| (item.digest, item.bytes))
            .collect();
        assert_eq!(
            named,
            [
                (ContentDigest::of(b"route"), None),
                (ContentDigest::of(b"map"), None)
            ]
        );
        assert_eq!(
            (rows.grants[0].max_tokens, rows.grants[0].wall_secs),
            (Some(400), Some(100))
        );

        for wider in [
            json!({"artifacts": [ContentDigest::of(b"route")]}),
            json!({"artifacts": [ContentDigest::of(b"route"), ContentDigest::of(b"hotel")]}),
            json!({"max_tokens": 401}),
            json!({"wall_secs": 101}),
            json!({"deadline": at(501)?}),
            json!({"deadline": at(10)?}),
            json!({"dependencies": ["work:unknown"]}),
        ] {
            let change = ask(&granted, wider)?;
            assert_eq!(decided(&book, &granted, &change)?, Decision::Protected);
        }
        let plain = grant("travel", 1, 500)?;
        assert_eq!(decided(&book, &plain, &change)?, Decision::Protected);
        assert_eq!(
            decided(&book, &review_grant(2, 500)?, &change)?,
            Decision::Conflict(None)
        );
        let mut revised = granted.clone();
        revised.revision = revision(2)?;
        assert_eq!(
            decided(&book, &revised, &change)?,
            Decision::Conflict(Some(2))
        );
        let mut revoked = granted.clone();
        revoked.revoked = true;
        assert_eq!(decided(&book, &revoked, &change)?, Decision::Protected);
        let two = AssistantInstanceId::parse("two")?;
        assert!(matches!(
            requested(&book, &[listed(&granted, vec![])?], &change, &two, at(10)?),
            Asked::Settled(Decision::Protected)
        ));

        // The team allows 1000 tokens, and 800 of them are taken.
        let taken = (2..=3)
            .map(|index| {
                requested_row(
                    &review_grant(index, 500)?,
                    &change,
                    ContributionStatus::Pending,
                )
            })
            .collect::<TestResult<Vec<_>>>()?;
        assert_eq!(
            settled(&book, listed(&granted, taken)?, &change)?,
            Decision::Protected
        );
        let empty = Book::empty(&scope()?);
        assert_eq!(decided(&empty, &granted, &change)?, Decision::Protected);
        advance(&mut book, &archive(1))?;
        assert_eq!(decided(&book, &granted, &change)?, Decision::Protected);
        Ok(())
    }

    #[test]
    fn a_repeated_request_finds_its_own_work() -> TestResult {
        let book = book()?;
        let mut granted = review_grant(1, 500)?;
        let change = ask(&granted, json!({}))?;
        let row = requested_row(&granted, &change, ContributionStatus::Admitted)?;
        let other = ask(&granted, json!({"brief": "Something else"}))?;
        let mut interrupted = row.clone();
        interrupted.work = None;
        // Also after the grant was revoked.
        for revoked in [false, true] {
            if revoked {
                granted.revoked = true;
                granted.revision = revision(2)?;
            }
            let listed = |row: &TeamContributionRow| -> TestResult<TeamLedgerView> {
                Ok(view(
                    "travel",
                    vec![grant_row(granted.clone())?],
                    vec![row.clone()],
                ))
            };
            assert_eq!(settled(&book, listed(&row)?, &change)?, Decision::Done);
            assert_eq!(
                settled(&book, listed(&row)?, &other)?,
                Decision::Conflict(Some(1))
            );
            // Without its job an admission still needs the current grant.
            let expected = if revoked {
                Decision::Conflict(Some(2))
            } else {
                Decision::Ready
            };
            assert_eq!(settled(&book, listed(&interrupted)?, &change)?, expected);

            let rows = build(&book, &[listed(&row)?])?;
            assert_eq!(rows.revision(&change), Some(1));
            let request = request(Action::Apply {
                change: change.clone(),
                review: "ab".repeat(32),
                review_until: at(150)?,
            })?;
            Reply {
                instance: request.instance.clone(),
                definition: request.definition.clone(),
                config_revision: request.config_revision,
                grant_revision: request.grant_revision,
                sharing_revision: revision(1)?,
                checked_at: at(100)?,
                expires_at: at(150)?,
                writable: true,
                snapshot: None,
                result: rows.saved(&change, false)?,
            }
            .validate_for(&request)?;
        }
        Ok(())
    }

    /// The book of `book` with the third member `three`.
    fn wider_book() -> TestResult<Book> {
        let mut book = book()?;
        let mut content = content("one")?;
        content.members.push(serde_json::from_value(
            json!({"instance": "three", "role": "reviewer"}),
        )?);
        advance(&mut book, &update(1, content))?;
        Ok(book)
    }

    /// One task with a part of this many tokens for each grant.
    fn task(grants: &[(&PeerReadGrant, u64)]) -> TestResult<Change> {
        let recipients = grants
            .iter()
            .map(|(grant, tokens)| {
                Ok(json!({
                    "grant": grant_row((*grant).clone())?.id.to_string(), "grant_revision": 1,
                    "recipient": grant.recipient.instance.key.instance_id,
                    "max_tokens": tokens, "wall_secs": 100, "deadline": at(400)?,
                }))
            })
            .collect::<TestResult<Vec<_>>>()?;
        let change: Change = serde_json::from_value(json!({
            "kind": "assign_task", "request_id": "task-1", "group": "travel",
            "contribution_kind": "review", "recipients": recipients,
            "task": {
                "brief": "Compare both routes", "criteria": ["Times fit"],
                "artifacts": [ContentDigest::of(b"map"), ContentDigest::of(b"route")],
            },
        }))?;
        change.validate()?;
        Ok(change)
    }

    /// How many parts are open and stored, or why nothing is allowed.
    fn parts(
        book: &Book,
        view: TeamLedgerView,
        change: &Change,
    ) -> TestResult<Result<(usize, usize), Decision>> {
        let one = AssistantInstanceId::parse("one")?;
        let found = requested_all(book, &[view], change, &one, at(10)?);
        Ok(found.map(|parts| (parts.open.len(), parts.stored.len())))
    }

    #[test]
    fn a_task_is_allowed_as_a_whole_and_within_the_shared_limits() -> TestResult {
        let book = wider_book()?;
        let (two, three) = (review_by("two", 1)?, review_by("three", 2)?);
        let listed = |rows| -> TestResult<TeamLedgerView> {
            let grants = vec![grant_row(two.clone())?, grant_row(three.clone())?];
            Ok(view("travel", grants, rows))
        };
        let change = task(&[(&two, 400), (&three, 400)])?;
        assert_eq!(parts(&book, listed(vec![])?, &change)?, Ok((2, 0)));

        // Each part fits on its own beside the 400 tokens that are taken, but
        // both together exceed the 1000 of the team.
        let taken = requested_row(
            &review_by("two", 3)?,
            &ask(&review_by("two", 3)?, json!({}))?,
            ContributionStatus::Pending,
        )?;
        for part in change.requests() {
            assert_eq!(
                parts(&book, listed(vec![taken.clone()])?, &part)?,
                Ok((1, 0))
            );
        }
        assert_eq!(
            parts(&book, listed(vec![taken.clone()])?, &change)?,
            Err(Decision::Protected)
        );
        let smaller = task(&[(&two, 300), (&three, 300)])?;
        assert_eq!(
            parts(&book, listed(vec![taken.clone()])?, &smaller)?,
            Ok((2, 0))
        );

        // One accepted part is kept, and only the other one is requested.
        let requests = change.requests();
        let row = requested_row(&two, &requests[0], ContributionStatus::Pending)?;
        assert_eq!(
            parts(&book, listed(vec![row.clone()])?, &change)?,
            Ok((1, 1))
        );
        let mut last = requested_row(&three, &requests[1], ContributionStatus::Admitted)?;
        assert_eq!(
            parts(&book, listed(vec![row.clone(), last.clone()])?, &change)?,
            Ok((0, 2))
        );
        // An interrupted admission is among the rows and not counted again:
        // 400 + 400 of 1000 tokens, and not 1200.
        last.work = None;
        assert_eq!(
            parts(&book, listed(vec![row.clone(), last.clone()])?, &change)?,
            Ok((1, 1))
        );
        let mut first = row;
        first.work = None;
        first.receipt.status = ContributionStatus::Admitted;
        assert_eq!(
            parts(&book, listed(vec![first, last])?, &change)?,
            Ok((2, 0))
        );

        // One part that is not allowed refuses all of them.
        assert_eq!(
            parts(
                &book,
                listed(vec![])?,
                &task(&[(&two, 400), (&three, 401)])?
            )?,
            Err(Decision::Protected)
        );
        let foreign = review_by("four", 4)?;
        assert_eq!(
            parts(
                &book,
                listed(vec![])?,
                &task(&[(&two, 400), (&foreign, 400)])?
            )?,
            Err(Decision::Conflict(None))
        );
        let other = ask(&three, json!({"brief": "Something else"}))?;
        let used = requested_row(&three, &other, ContributionStatus::Pending)?;
        assert_eq!(
            parts(&book, listed(vec![used])?, &change)?,
            Err(Decision::Conflict(Some(1)))
        );
        assert_eq!(
            parts(&book, listed(vec![])?, &archive(2))?,
            Err(Decision::Protected)
        );
        Ok(())
    }

    #[test]
    fn a_partly_accepted_task_names_only_its_own_work() -> TestResult {
        let book = wider_book()?;
        let (two, three) = (review_by("two", 1)?, review_by("three", 2)?);
        let change = task(&[(&two, 400), (&three, 400)])?;
        let requests = change.requests();
        let row = requested_row(&two, &requests[0], ContributionStatus::Admitted)?;
        let other = ask(&three, json!({"brief": "Something else"}))?;
        let used = requested_row(&three, &other, ContributionStatus::Admitted)?;
        let mut unfinished = requested_row(&three, &requests[1], ContributionStatus::Admitted)?;
        unfinished.work = None;
        let request = request(Action::Apply {
            change: change.clone(),
            review: "ab".repeat(32),
            review_until: at(150)?,
        })?;
        let grants = || -> TestResult<Vec<TeamGrantRow>> {
            Ok(vec![grant_row(two.clone())?, grant_row(three.clone())?])
        };
        for rows in [
            vec![row.clone()],
            vec![row.clone(), used],
            vec![row.clone(), unfinished],
        ] {
            let rows = build(&book, &[view("travel", grants()?, rows)])?;
            assert_eq!(rows.revision(&change), Some(1));
            let result = rows.saved(&change, false)?;
            let Outcome::TaskAssigned {
                rows: parts,
                replay: false,
            } = &result
            else {
                return Err("task".into());
            };
            let found: Vec<_> = parts
                .iter()
                .map(|part| (part.recipient.as_str(), part.contribution.is_some()))
                .collect();
            assert_eq!(found, [("two", true), ("three", false)]);
            Reply {
                instance: request.instance.clone(),
                definition: request.definition.clone(),
                config_revision: request.config_revision,
                grant_revision: request.grant_revision,
                sharing_revision: revision(1)?,
                checked_at: at(100)?,
                expires_at: at(150)?,
                writable: true,
                snapshot: None,
                result,
            }
            .validate_for(&request)?;
        }
        let rows = build(&book, &[view("travel", grants()?, vec![])])?;
        assert!(rows.saved(&change, false).is_err());
        assert_eq!(rows.revision(&change), None);
        assert_eq!(asked(&book, &rows, &change)?, Decision::Protected);
        Ok(())
    }

    #[test]
    fn a_receipt_shows_the_result_and_only_measured_use() -> TestResult {
        let granted = review_grant(1, 500)?;
        let change = ask(&granted, json!({}))?;
        let evidence = ArtifactRead {
            digest: ContentDigest::of(b"stored result"),
            bytes: 13,
        };
        let mut done = requested_row(&granted, &change, ContributionStatus::Verified { evidence })?;
        done.revision = revision(3)?;
        done.wall_secs = Some(7);
        done.output = Some(Box::new(serde_json::from_value(json!({
            "findings": ["Both arrive at noon."],
            "checks": [{"criterion": "Times fit", "outcome": "met"}],
        }))?));
        for tokens in [Some(90), None] {
            done.tokens = tokens;
            let rows = build(&book()?, &[view("travel", vec![], vec![done.clone()])])?;
            assert_eq!(rows.groups[0].used_tokens, tokens);
            assert_eq!(rows.groups[0].used_wall_secs, Some(7));
            let request = request(Action::Receipt {
                contribution: rows.contributions[0].id.clone(),
            })?;
            let result = rows.section(&request.action)?.ok_or("section")?;
            let Outcome::Receipt { receipt } = &result else {
                return Err("receipt".into());
            };
            assert!(receipt.contribution.kind == AssistantContributionKind::Review);
            assert_eq!((receipt.tokens, receipt.wall_secs), (tokens, Some(7)));
            assert!(receipt.output.as_ref() == done.output.as_deref());
            Reply {
                instance: request.instance.clone(),
                definition: request.definition.clone(),
                config_revision: request.config_revision,
                grant_revision: request.grant_revision,
                sharing_revision: revision(1)?,
                checked_at: at(100)?,
                expires_at: at(150)?,
                writable: true,
                snapshot: Some(rows.snapshot()?),
                result,
            }
            .validate_for(&request)?;
        }
        Ok(())
    }

    #[test]
    fn work_waits_for_its_deadline_and_dependencies() -> TestResult {
        let granted = review_grant(1, 500)?;
        let change = ask(&granted, json!({}))?;
        let mut row = requested_row(&granted, &change, ContributionStatus::Admitted)?;
        assert_eq!(waiting_reason(&row, at(10)?), None);
        row.open_dependencies = true;
        assert_eq!(waiting_reason(&row, at(10)?), Some(Blocked::DependencyOpen));
        assert_eq!(
            waiting_reason(&row, at(400)?),
            Some(Blocked::DeadlinePassed)
        );
        let plain = work(
            &grant("travel", 1, 5)?,
            ContributionStatus::Admitted,
            1,
            None,
        )?;
        assert_eq!(waiting_reason(&plain, at(10)?), None);
        Ok(())
    }

    #[test]
    fn rows_bind_to_a_team_only_by_its_exact_name() -> TestResult {
        let book = book()?;
        let named = grant("travel", 1, 500)?;
        let free = grant("Travel", 1, 500)?;
        let rows = build(
            &book,
            &[
                view(
                    "Travel",
                    vec![grant_row(free.clone())?],
                    vec![work(&free, ContributionStatus::Pending, 2, None)?],
                ),
                view("travel", vec![grant_row(named)?], vec![]),
            ],
        )?;
        for row in &rows.grants {
            let expected = (row.team == "travel").then(|| "travel".to_owned());
            assert_eq!(row.group, expected);
        }
        let pending = &rows.contributions[0];
        assert!(pending.group.is_none() && pending.updated_at.is_none());
        assert!(pending.state == State::OutcomeUnknown && !pending.can_cancel);
        assert_eq!(
            rows.origins.get(&pending.id).map(String::as_str),
            Some("Travel")
        );
        assert_eq!(rows.ledger_teams, ["Travel", "travel"]);
        assert_eq!(rows.groups[0].used_tokens, Some(0));
        assert_eq!(rows.groups[0].used_wall_secs, Some(0));

        // The time of a contribution of the team itself is unknown, not zero.
        let named = grant("travel", 1, 500)?;
        let pending = work(&named, ContributionStatus::Pending, 2, None)?;
        let rows = build(&book, &[view("travel", vec![], vec![pending])])?;
        assert_eq!(rows.groups[0].used_tokens, Some(0));
        assert_eq!(rows.groups[0].used_wall_secs, None);
        Ok(())
    }

    /// The first ledger for the standing permissions of `travel`.
    fn asking_ledger() -> TestResult<String> {
        Ok(asking_team(group_digest(&scope()?, "travel")?, 0))
    }

    #[test]
    fn a_reserved_ledger_belongs_to_its_team_without_its_grants() -> TestResult {
        let book = book()?;
        let ledger = asking_ledger()?;
        let mut derived = review_grant(1, 500)?;
        derived.team_id.clone_from(&ledger);
        let row = work(&derived, ContributionStatus::Failed, 2, Some(5))?;
        let rows = build(
            &book,
            &[view(
                &ledger,
                vec![grant_row(derived.clone())?],
                vec![row.clone()],
            )],
        )?;
        assert!(rows.grants.is_empty() && rows.ledger_teams.is_empty());
        let shown = &rows.contributions[0];
        assert_eq!(shown.group.as_deref(), Some("travel"));
        assert!(shown.step.is_none());
        assert_eq!(rows.origins.get(&shown.id), Some(&ledger));

        // The reserved name of another team or owner belongs to nothing here.
        let foreign = asking_team(ContentDigest::of(b"group"), 0);
        assert!(book.group_of(&foreign).is_none());
        let rows = build(&book, &[view(&foreign, vec![], vec![row])])?;
        assert!(rows.contributions[0].group.is_none());

        // No team can take such a name.
        let taken = asked(&book, &Rows::default(), &create(&ledger)?)?;
        assert_eq!(taken, Decision::Protected);
        Ok(())
    }

    #[test]
    fn all_ledgers_of_a_team_share_its_limits() -> TestResult {
        let book = book()?;
        let team = book.team("travel").ok_or("team")?;
        let ledger = asking_ledger()?;
        let grant = review_grant(1, 500)?;
        let row = requested_row(
            &grant,
            &ask(&grant, json!({}))?,
            ContributionStatus::Pending,
        )?;
        let left = |views: &[TeamLedgerView], ledger: &str| {
            let limit = limit_left(team, &book, views, ledger);
            (limit.max_tokens, limit.wall_secs)
        };
        // The ledger counts its own work itself.
        let named = view("travel", vec![], vec![row.clone()]);
        let views = [named, view("Travel", vec![], vec![row.clone()])];
        assert_eq!(left(&views, "travel"), (1000, 600));
        assert_eq!(left(&views, &ledger), (600, 500));
        let reserved = view(&ledger, vec![], vec![row.clone(), row.clone(), row]);
        // More than everything is used, so nothing is left.
        assert_eq!(left(&[reserved], "travel"), (0, 300));
        Ok(())
    }

    /// `book` with a budget that leaves room for an answer, and more time.
    pub(in crate::personal_uia_team) fn funded_book() -> TestResult<Book> {
        let mut book = book()?;
        let mut content = content("one")?;
        content.budget = serde_json::from_value(json!({
            "max_tokens": 100_000, "wall_secs": 7200,
        }))?;
        content.deadline = at(1_000_000)?;
        advance(&mut book, &update(1, content))?;
        Ok(book)
    }

    /// What a device sends for a new grant without a plan step.
    fn work_grant(changes: Value) -> TestResult<AssistantWorkGrant> {
        let mut grant = json!({
            "request_id": "new-1", "group": "travel", "recipient": "two",
            "contribution_kind": "analysis", "brief": "Compare both routes",
            "max_tokens": 20_000, "wall_secs": 600, "expires_at": at(400)?,
        });
        for (name, value) in changes.as_object().ok_or("changes")? {
            grant[name] = value.clone();
        }
        Ok(serde_json::from_value(grant)?)
    }

    /// The draft of `one` at second 10.
    fn drafted(
        book: &Book,
        views: &[TeamLedgerView],
        grant: &AssistantWorkGrant,
        place: Option<Place>,
    ) -> TestResult<Draft> {
        let pair = (&record("one")?, &record(grant.recipient.as_str())?);
        let terms = GrantTerms::from(grant);
        Ok(draft(
            book,
            views,
            &terms,
            pair,
            NonZeroU64::MIN,
            place,
            at(10)?,
        )?)
    }

    fn opened(draft: Draft) -> TestResult<Drafted> {
        match draft {
            Draft::Open(drafted) => Ok(*drafted),
            _ => Err("no new grant".into()),
        }
    }

    /// The grant that this draft would write.
    pub(in crate::personal_uia_team) fn new_grant(draft: Draft) -> TestResult<PeerReadGrant> {
        Ok(opened(draft)?.grant)
    }

    fn protected(draft: &Draft) -> bool {
        matches!(draft, Draft::Settled(Decision::Protected))
    }

    /// A finished review under this grant, with a stored result.
    fn completed(grant: &PeerReadGrant) -> TestResult<TeamContributionRow> {
        let output: ContributionResult = serde_json::from_value(json!({
            "findings": ["Both arrive at noon."],
            "checks": [{"criterion": "Times fit", "outcome": "met"}],
        }))?;
        let bytes = serde_json::to_vec(&output)?;
        let evidence = ArtifactRead {
            digest: ContentDigest::of(&bytes),
            bytes: u32::try_from(bytes.len())?,
        };
        let status = ContributionStatus::Verified { evidence };
        let mut row = requested_row(grant, &ask(grant, json!({}))?, status)?;
        row.output = Some(Box::new(output));
        Ok(row)
    }

    #[test]
    fn a_new_grant_has_the_terms_of_the_owner_and_nothing_else() -> TestResult {
        let book = funded_book()?;
        let asked = work_grant(json!({}))?;
        let new = opened(drafted(&book, &[], &asked, None)?)?;
        let grant = &new.grant;
        let terms = grant.work.as_ref().ok_or("terms")?;
        assert_eq!(
            grant.team_id,
            work_team(group_digest(&scope()?, "travel")?, 0)
        );
        assert_eq!(grant.project, work_project(owner_digest(&scope()?)?));
        assert_eq!(
            grant.artifact.digest,
            ContentDigest::of(asked.brief.as_bytes())
        );
        assert_eq!(grant.artifact.max_bytes.get(), 19);
        assert!(terms.artifacts.is_empty() && terms.kind == asked.kind);
        assert_eq!(
            (terms.max_tokens, terms.wall_secs, grant.expires_at),
            (asked.max_tokens, asked.wall_secs, asked.expires_at)
        );
        assert!(!grant.revoked && grant.revision == NonZeroU64::MIN && !new.stored);
        let shown = new.preview().ok_or("preview")?;
        assert!(shown.step.is_none() && shown.project.is_none() && shown.plan.is_none());
        assert_eq!(shown.brief, asked.brief);
        assert_eq!(shown.shared.len(), 1);
        assert_eq!(shown.recipient_provider, "fixture-provider");
        assert_eq!(shown.recipient_model, "fixture-model");

        for changes in [
            json!({"recipient": "one"}),
            json!({"recipient": "three"}),
            json!({"group": "attic"}),
            json!({"expires_at": at(10)?}),
            json!({"expires_at": at(1_000_001)?}),
            json!({"max_tokens": 100_001}),
            json!({"step": "routes"}),
            json!({"results": ["12".repeat(32)]}),
        ] {
            let refused = drafted(&book, &[], &work_grant(changes.clone())?, None)?;
            assert!(protected(&refused), "{changes}");
        }
        for changes in [
            json!({"max_tokens": 500}),
            json!({"wall_secs": 3601}),
            json!({"brief": "Both\0routes"}),
        ] {
            let refused = drafted(&book, &[], &work_grant(changes)?, None)?;
            assert!(matches!(refused, Draft::Unfit));
        }

        let mut silent = record("two")?;
        silent.model_route = None;
        let terms = GrantTerms::from(&asked);
        let pair = (&record("one")?, &silent);
        let refused = draft(&book, &[], &terms, pair, NonZeroU64::MIN, None, at(10)?)?;
        assert!(protected(&refused));
        let mut archived = funded_book()?;
        advance(&mut archived, &archive(2))?;
        for closed in [archived, Book::empty(&scope()?)] {
            assert!(protected(&drafted(&closed, &[], &asked, None)?));
        }
        Ok(())
    }

    #[test]
    fn only_finished_results_of_the_same_team_can_be_shared() -> TestResult {
        let book = funded_book()?;
        let done = completed(&review_grant(1, 500)?)?;
        let id = done.id.to_string();
        let listed = |team: &str, row: &TeamContributionRow| {
            let rows = vec![row.clone()];
            [view(team, vec![], rows)]
        };
        let analysis = work_grant(json!({"results": [id]}))?;
        let new = opened(drafted(&book, &listed("travel", &done), &analysis, None)?)?;
        let ContributionStatus::Verified { evidence } = done.receipt.status else {
            return Err("evidence".into());
        };
        let shared: Vec<_> = new
            .grant
            .artifacts()
            .map(|artifact| (artifact.digest, artifact.max_bytes.get()))
            .collect();
        assert_eq!(
            shared,
            [
                (ContentDigest::of(analysis.brief.as_bytes()), 19),
                (evidence.digest, evidence.bytes),
            ]
        );
        // The exact bytes behind both are published with the grant.
        for (artifact, bytes) in &new.parts {
            assert_eq!(artifact.digest, ContentDigest::of(bytes));
        }

        // It was written by `two`, who cannot review it.
        let review = work_grant(json!({"results": [id], "contribution_kind": "review"}))?;
        let own = drafted(&book, &listed("travel", &done), &review, None)?;
        assert!(protected(&own));
        for team in ["Travel", INCIDENT_TEAM] {
            let foreign = drafted(&book, &listed(team, &done), &analysis, None)?;
            assert!(protected(&foreign), "{team}");
        }
        let mut withdrawn = done.clone();
        withdrawn.approval = ContributionApproval::Revoked;
        let mut unfinished = done.clone();
        unfinished.receipt.status = ContributionStatus::Failed;
        let mut missing = done.clone();
        missing.output = None;
        let mut altered = done;
        altered.output = Some(Box::new(serde_json::from_value(json!({
            "findings": ["Another result."],
            "checks": [{"criterion": "Times fit", "outcome": "met"}],
        }))?));
        for row in [withdrawn, unfinished, missing, altered] {
            let refused = drafted(&book, &listed("travel", &row), &analysis, None)?;
            assert!(protected(&refused));
        }
        Ok(())
    }

    #[test]
    fn a_repeated_request_never_creates_a_second_grant() -> TestResult {
        let book = funded_book()?;
        let asked = work_grant(json!({}))?;
        let new = opened(drafted(&book, &[], &asked, None)?)?;
        // The private plan has a revision only once the grant is written.
        let mut written = new.grant.clone();
        written.plan_revision = RevisionId::new(7);
        let ledger = |grants: Vec<TeamGrantRow>| [view(&new.grant.team_id, grants, vec![])];
        let views = ledger(vec![grant_row(written.clone())?]);
        let Draft::Stored(found) = drafted(&book, &views, &asked, None)? else {
            return Err("stored grant".into());
        };
        assert!(found.stored && found.grant == written);
        assert!(found.holds(NonZeroU64::MIN, at(10)?));
        assert!(!found.holds(NonZeroU64::MIN, at(400)?));
        // A restart voids it.
        assert!(!found.holds(revision(2)?, at(10)?));

        for changes in [
            json!({"brief": "Something else"}),
            json!({"max_tokens": 20_001}),
            json!({"wall_secs": 601}),
            json!({"expires_at": at(401)?}),
            json!({"contribution_kind": "review"}),
            json!({"step": "routes"}),
        ] {
            let other = drafted(&book, &views, &work_grant(changes.clone())?, None)?;
            let conflict = matches!(other, Draft::Settled(Decision::Conflict(Some(1))));
            assert!(conflict, "{changes}");
        }

        // It stays the answer after its end, and is not created again.
        let mut ended = written.clone();
        ended.revoked = true;
        ended.revision = revision(2)?;
        let ended = ledger(vec![grant_row(ended)?]);
        let Draft::Stored(found) = drafted(&book, &ended, &asked, None)? else {
            return Err("revoked grant".into());
        };
        assert!(!found.holds(NonZeroU64::MIN, at(10)?));

        // Another request gets its own place, in the next ledger if this one
        // is full, and the first request still finds its grant.
        let second = work_grant(json!({"request_id": "new-2"}))?;
        let other = opened(drafted(&book, &views, &second, None)?)?;
        assert_eq!(other.grant.team_id, written.team_id);
        assert_ne!(other.grant.occurrence, written.occurrence);
        let full = ledger(vec![grant_row(written)?; MAX_WORK_PER_LEDGER]);
        let next = opened(drafted(&book, &full, &second, None)?)?;
        assert_eq!(
            next.grant.team_id,
            work_team(group_digest(&scope()?, "travel")?, 1)
        );
        let repeated = drafted(&book, &full, &asked, None)?;
        assert!(matches!(repeated, Draft::Stored(_)));
        let [full] = full;
        let mut many = vec![full];
        many.resize_with(requests::MAX_LEDGERS, || view("Travel", vec![], vec![]));
        assert!(protected(&drafted(&book, &many, &second, None)?));
        Ok(())
    }

    #[test]
    fn a_grant_for_a_step_stays_with_the_plan_of_its_ledger() -> TestResult {
        let book = funded_book()?;
        let asked = work_grant(json!({"step": "routes"}))?;
        let place = |project: &str, revision| -> TestResult<Option<Place>> {
            Ok(Some(Place {
                project: project.into(),
                plan: PlanId::parse("p-1")?,
                revision: RevisionId::new(revision),
                step: TaskId::new("routes"),
            }))
        };
        let new = opened(drafted(&book, &[], &asked, place("trip", 4)?)?)?;
        assert_eq!(new.grant.team_id, "travel");
        assert_eq!(new.grant.team_bytes.get(), MAX_TEAM_BYTES);
        let shown = new.preview().ok_or("preview")?;
        assert_eq!(shown.step.as_deref(), Some("routes"));
        assert_eq!(shown.plan_revision, Some(4));

        // The plan and the byte limit of the ledger were fixed before.
        let present = grant("travel", 1, 500)?;
        let mut views = [view("travel", vec![grant_row(present.clone())?], vec![])];
        for revision in [4, 5] {
            let new = opened(drafted(&book, &views, &asked, place("trip", revision)?)?)?;
            assert_eq!(new.grant.team_bytes, present.team_bytes);
        }
        for other in [place("trip", 3)?, place("elsewhere", 4)?] {
            assert!(protected(&drafted(&book, &views, &asked, other)?));
        }
        let mut row = work(&present, ContributionStatus::Failed, 2, Some(5))?;
        row.receipt.reserved_bytes = 990;
        views[0].contributions.push(row);
        assert!(protected(&drafted(
            &book,
            &views,
            &asked,
            place("trip", 4)?
        )?));
        Ok(())
    }

    #[test]
    fn a_new_grant_is_listed_with_its_team_and_can_be_used_and_revoked() -> TestResult {
        let book = funded_book()?;
        let asked_for = work_grant(json!({}))?;
        let granted = new_grant(drafted(&book, &[], &asked_for, None)?)?;
        let ledger = granted.team_id.clone();
        let views = [view(&ledger, vec![grant_row(granted.clone())?], vec![])];
        let rows = build(&book, &views)?;
        assert!(rows.ledger_teams.is_empty());
        let [row] = rows.grants.as_slice() else {
            return Err("one grant".into());
        };
        assert_eq!(
            (row.team.as_str(), row.group.as_deref()),
            ("travel", Some("travel"))
        );
        assert!(row.can_revoke && !row.has_step());
        assert_eq!(rows.grant_ledgers.get(&row.id), Some(&ledger));
        let revoke = Change::RevokeGrant {
            id: row.id.clone(),
            expected: 1,
        };
        assert_eq!(asked(&book, &rows, &revoke)?, Decision::Ready);

        let create_grant = Change::CreateGrant {
            grant: Box::new(asked_for),
        };
        create_grant.validate()?;
        // The pure decision on listed rows never allows it.
        assert_eq!(asked(&book, &rows, &create_grant)?, Decision::Protected);
        assert_eq!(rows.revision(&create_grant), Some(1));
        let request = request(Action::Apply {
            change: create_grant.clone(),
            review: "ab".repeat(32),
            review_until: at(150)?,
        })?;
        Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: revision(1)?,
            checked_at: at(100)?,
            expires_at: at(150)?,
            writable: true,
            snapshot: None,
            result: rows.saved(&create_grant, false)?,
        }
        .validate_for(&request)?;
        assert!(build(&book, &[])?.saved(&create_grant, false).is_err());

        let change: Change = serde_json::from_value(json!({
            "kind": "request_contribution", "request_id": "ask-1", "group": "travel",
            "grant": row.id, "grant_revision": 1, "recipient": "two",
            "contribution_kind": "analysis",
            "spec": {
                "brief": "Compare both routes", "artifacts": [granted.artifact.digest],
                "max_tokens": 20_000, "wall_secs": 600, "deadline": at(400)?,
            },
        }))?;
        change.validate()?;
        let one = AssistantInstanceId::parse("one")?;
        let Asked::Open(part) = requested(&book, &views, &change, &one, at(10)?) else {
            return Err("open request".into());
        };
        // Its use counts against the limits of the team in every ledger.
        let mut used = work(&granted, ContributionStatus::Pending, 2, Some(5))?;
        used.receipt.request = part.request.clone();
        let team = book.team("travel").ok_or("team")?;
        let taken = [view(&ledger, vec![], vec![used])];
        let left = limit_left(team, &book, &taken, "travel");
        assert_eq!((left.max_tokens, left.wall_secs), (80_000, 6600));
        assert!(build(&book, &taken)?.contributions[0].step.is_none());

        // The reserved name of another team or owner belongs to nothing here,
        // and no team can take one.
        let foreign = work_team(ContentDigest::of(b"group"), 0);
        assert!(book.group_of(&foreign).is_none());
        let hidden = build(&book, &[view(&foreign, vec![grant_row(granted)?], vec![])])?;
        assert!(hidden.grants.is_empty());
        let taken = asked(&book, &Rows::default(), &create(&ledger)?)?;
        assert_eq!(taken, Decision::Protected);
        Ok(())
    }

    #[test]
    fn a_review_of_a_grant_covers_the_whole_grant() -> TestResult {
        let book = funded_book()?;
        let share = Share {
            device: DeviceId::try_from_str("phone")?,
            instance: AssistantInstanceId::parse("one")?,
            binding: ContentDigest::of(b"binding"),
            expires_at: at(900)?,
            revision: revision(3)?,
            writable: true,
            creates: true,
        };
        let until = at(90)?;
        let asked = work_grant(json!({}))?;
        let change = Change::CreateGrant {
            grant: Box::new(asked.clone()),
        };
        assert!(creates_grant(&change) && !creates_grant(&archive(1)));
        let mut new = opened(drafted(&book, &[], &asked, None)?)?;
        let given = grant_review(&share, &change, &new, until)?
            .to_hex()
            .to_string();
        let covers = |share: &Share, drafted: &Drafted, until| -> TestResult<bool> {
            let expected = grant_review(share, &change, drafted, until)?;
            Ok(same_review(expected, &given))
        };
        assert!(covers(&share, &new, until)? && !covers(&share, &new, at(91)?)?);
        // The review of another kind of change never fits.
        assert!(!reviewed(&share, &change, until, &given)?);

        // The stored grant still fits, also after it was revoked.
        let mut written = new.grant.clone();
        written.plan_revision = RevisionId::new(7);
        written.revision = revision(2)?;
        written.revoked = true;
        let team = written.team_id.clone();
        let views = [view(&team, vec![grant_row(written)?], vec![])];
        let Draft::Stored(stored) = drafted(&book, &views, &asked, None)? else {
            return Err("stored grant".into());
        };
        assert!(covers(&share, &stored, until)?);

        // Another model, configuration or epoch needs a new review.
        if let Some(route) = &mut new.recipient.model_route {
            route.model = harw_types::ModelId::try_from_str("another-model")?;
        }
        assert!(!covers(&share, &new, until)?);
        let mut new = opened(drafted(&book, &[], &asked, None)?)?;
        new.grant.recipient.config_revision = revision(2)?;
        assert!(!covers(&share, &new, until)?);
        let mut new = opened(drafted(&book, &[], &asked, None)?)?;
        new.grant.issuer.instance.coordinator.epoch = revision(2)?;
        assert!(!covers(&share, &new, until)?);
        Ok(())
    }

    #[test]
    fn an_older_release_loads_and_cannot_create_grants() -> TestResult {
        let share = Share {
            device: DeviceId::try_from_str("phone")?,
            instance: AssistantInstanceId::parse("one")?,
            binding: ContentDigest::of(b"binding"),
            expires_at: at(900)?,
            revision: revision(3)?,
            writable: true,
            creates: false,
        };
        let stored = json!(share);
        assert!(stored.get("creates").is_none());
        let read: Share = serde_json::from_value(stored.clone())?;
        assert!(read.writable && !read.creates);
        assert_eq!(json!(read), stored);
        Ok(())
    }

    #[test]
    fn only_accepted_own_work_of_an_earlier_start_is_resumed() -> TestResult {
        let grant = review_grant(1, 500)?;
        let change = ask(&grant, json!({}))?;
        let row = |status| requested_row(&grant, &change, status);
        let mut instance = grant.issuer.instance.clone();
        let accepted = row(ContributionStatus::Admitted)?;
        // Its own worker was started in this epoch.
        assert!(!left_behind(&accepted, &instance));
        instance.coordinator.epoch = revision(2)?;
        assert!(left_behind(&accepted, &instance));
        for begun in [
            ContributionStatus::Pending,
            ContributionStatus::Failed,
            ContributionStatus::Cancelled { started: false },
        ] {
            assert!(!left_behind(&row(begun)?, &instance));
        }
        let mut incident = accepted.clone();
        incident.receipt.request.team_id = INCIDENT_TEAM.into();
        assert!(!left_behind(&incident, &instance));
        let mut check = accepted.clone();
        check.receipt.request.work = None;
        assert!(!left_behind(&check, &instance));
        instance.key.instance_id = AssistantInstanceId::parse("two")?;
        assert!(!left_behind(&accepted, &instance));
        Ok(())
    }

    #[test]
    fn the_first_reason_that_blocks_admitted_work_is_reported() {
        let (yes, no) = (|| true, || false);
        for (approval, reason) in [
            (ContributionApproval::PlanChanged, Blocked::PlanChanged),
            (ContributionApproval::Missing, Blocked::GrantMissing),
            (ContributionApproval::Revoked, Blocked::GrantRevoked),
            (ContributionApproval::Expired, Blocked::GrantExpired),
            (ContributionApproval::Current, Blocked::MemberUnavailable),
        ] {
            assert_eq!(blocked_reason(approval, &no, &no), Some(reason));
        }
        let current = ContributionApproval::Current;
        assert_eq!(
            blocked_reason(current, &yes, &no),
            Some(Blocked::WorkPaused)
        );
        assert_eq!(blocked_reason(current, &yes, &yes), None);
    }

    #[test]
    fn only_admitted_work_is_blocked() -> TestResult {
        let book = book()?;
        let grant = grant("travel", 1, 500)?;
        let mut admitted = work(&grant, ContributionStatus::Admitted, 1, Some(5))?;
        admitted.approval = ContributionApproval::PlanChanged;
        let mut running = work(&grant, ContributionStatus::Pending, 2, Some(5))?;
        running.running = true;
        for (row, state, blocked, stale) in [
            (
                admitted,
                State::Blocked,
                Some(Blocked::PlanChanged),
                Some(true),
            ),
            (running, State::Running, None, None),
        ] {
            let views = [view("travel", vec![], vec![row])];
            let rows = Rows::build(&book, &views, at(100)?, true, &|_| {
                Some(Blocked::PlanChanged)
            });
            let row = &rows.contributions[0];
            assert!(row.state == state && row.can_cancel);
            assert_eq!((row.blocked, row.stale), (blocked, stale));
        }
        Ok(())
    }

    #[test]
    fn pages_end_at_a_full_page_and_at_the_listing_limit() {
        let rows: Vec<u16> = (0..300).collect();
        let next = |count: usize, offset| {
            let (page, next) = page(rows[..count].iter(), offset);
            (page.len(), next)
        };
        assert_eq!(next(7, 0), (7, None));
        assert_eq!(next(8, 0), (8, None));
        assert_eq!(next(9, 0), (8, Some(8)));
        assert_eq!(next(9, 8), (1, None));
        assert_eq!(next(9, 100), (0, None));
        assert_eq!(next(300, 240), (8, Some(248)));
        assert_eq!(next(300, 248), (8, None));
        assert_eq!(next(300, 256), (0, None));
        assert_eq!(page(rows.iter(), 8).0, (8..16).collect::<Vec<u16>>());
    }

    #[test]
    fn sections_of_one_state_share_their_snapshot() -> TestResult {
        let mut book = book()?;
        advance(&mut book, &create("attic")?)?;
        book.groups[1].archived = true;
        let mut grants = (1..=9)
            .map(|index| grant_row(grant("travel", index, 500)?))
            .collect::<TestResult<Vec<_>>>()?;
        let before = build(&book, &[view("travel", grants.clone(), vec![])])?;
        let snapshot = before.snapshot()?;
        assert_eq!(
            build(&book, &[view("travel", grants.clone(), vec![])])?.snapshot()?,
            snapshot
        );
        for (action, count, following) in [
            (
                Action::Groups {
                    archived: false,
                    offset: 0,
                },
                1,
                None,
            ),
            (
                Action::Groups {
                    archived: true,
                    offset: 0,
                },
                2,
                None,
            ),
            (
                Action::Grants {
                    group: None,
                    offset: 0,
                },
                8,
                Some(8),
            ),
            (
                Action::Grants {
                    group: Some("travel".into()),
                    offset: 8,
                },
                1,
                None,
            ),
        ] {
            let request = request(action)?;
            let result = before.section(&request.action)?.ok_or("section")?;
            let (rows, next) = match &result {
                Outcome::Groups { rows, next_offset } => (rows.len(), *next_offset),
                Outcome::Grants { rows, next_offset } => (rows.len(), *next_offset),
                _ => return Err("another section".into()),
            };
            assert_eq!((rows, next), (count, following));
            Reply {
                instance: request.instance.clone(),
                definition: request.definition.clone(),
                config_revision: request.config_revision,
                grant_revision: request.grant_revision,
                sharing_revision: revision(1)?,
                checked_at: at(100)?,
                expires_at: at(190)?,
                writable: true,
                snapshot: Some(before.snapshot()?),
                result,
            }
            .validate_for(&request)?;
        }
        grants[0].grant.revoked = true;
        let after = build(&book, &[view("travel", grants, vec![])])?;
        assert_ne!(after.snapshot()?, snapshot);
        // A revoked grant sorts behind every open one.
        assert!(after.grants[8].revoked && !after.grants[0].revoked);

        let missing = Action::Receipt {
            contribution: "12".repeat(32),
        };
        assert!(matches!(after.section(&missing), Err(HostError::NotFound)));
        Ok(())
    }

    #[test]
    fn a_receipt_reports_known_use_and_the_verified_digest() -> TestResult {
        let grant = grant("travel", 1, 500)?;
        let evidence = ArtifactRead {
            digest: ContentDigest::of(b"route"),
            bytes: 3,
        };
        let done = work(
            &grant,
            ContributionStatus::Verified { evidence },
            3,
            Some(6),
        )?;
        let rows = build(&book()?, &[view("travel", vec![], vec![done])])?;
        let action = Action::Receipt {
            contribution: rows.contributions[0].id.clone(),
        };
        let Some(Outcome::Receipt { receipt }) = rows.section(&action)? else {
            return Err("receipt".into());
        };
        assert!(receipt.contribution.state == State::Completed);
        assert_eq!(receipt.contribution.result, Some(evidence.digest));
        assert_eq!((receipt.tokens, receipt.wall_secs), (Some(0), None));
        assert!(receipt.output.is_none());
        Ok(())
    }

    #[test]
    fn the_stored_teams_belong_to_one_owner_and_are_read_without_a_trace() -> TestResult {
        let (temp, directory) = private_directory()?;
        let owner = scope()?;
        assert!(read_book(&directory, &owner)?.groups.is_empty());
        assert!(Locked::open(&directory, &owner, false).is_err());
        assert_eq!(std::fs::read_dir(temp.path())?.count(), 0);

        let mut locked = Locked::open(&directory, &owner, true)?;
        let mut stored = book()?;
        assert!(matches!(
            locked.save(&stored, &|| false),
            Err(HostError::Revoked)
        ));
        assert!(read_book(&directory, &owner)?.groups.is_empty());
        locked.save(&stored, &|| true)?;
        assert!(matches!(
            Locked::open(&directory, &owner, false),
            Err(HostError::Busy(_))
        ));
        locked.book = stored.clone();
        stored.groups[0].coordinator_since = revision(9)?;
        assert!(locked.save(&stored, &|| true).is_err());
        drop(locked);
        let read = Locked::open(&directory, &owner, false)?;
        assert_eq!(digest(&read.book)?, digest(&book()?)?);
        drop(read);

        let mut foreign = owner.clone();
        foreign.user_id = "other".into();
        assert!(read_book(&directory, &foreign).is_err());

        let path = temp.path().join(FILE);
        let mut unknown = json!(book()?);
        unknown["note"] = json!("extra");
        std::fs::write(&path, serde_json::to_vec(&unknown)?)?;
        assert!(read_book(&directory, &owner).is_err());

        let elsewhere = temp.path().join("elsewhere");
        std::fs::write(&elsewhere, serde_json::to_vec(&book()?)?)?;
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o600))?;
        std::fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&elsewhere, &path)?;
        assert!(read_book(&directory, &owner).is_err());
        Ok(())
    }

    #[test]
    fn an_assistant_is_found_in_its_teams_and_releases() -> TestResult {
        let mut book = book()?;
        advance(&mut book, &archive(1))?;
        for (device, instance) in [("phone", "one"), ("tablet", "two")] {
            book.sharing_revision += 1;
            book.sharing.push(Share {
                device: DeviceId::try_from_str(device)?,
                instance: AssistantInstanceId::parse(instance)?,
                binding: ContentDigest::of(b"binding"),
                expires_at: at(900)?,
                revision: revision(book.sharing_revision)?,
                writable: instance == "two",
                creates: false,
            });
        }
        for (instance, role, coordinator, device) in [
            ("one", AssistantGroupRole::Contributor, true, "phone"),
            ("two", AssistantGroupRole::Reviewer, false, "tablet"),
        ] {
            let found = book.involving(&AssistantInstanceId::parse(instance)?);
            let ([team], [release]) = (found.teams.as_slice(), found.releases.as_slice()) else {
                return Err("one team and one release".into());
            };
            assert_eq!((team.id.as_str(), team.revision.get()), ("travel", 2));
            assert_eq!((team.role, team.coordinator), (role, coordinator));
            assert!(team.archived);
            assert_eq!(release.device.as_str(), device);
            assert_eq!(release.expires_at, at(900)?);
            assert_eq!(release.revision.get(), if coordinator { 1 } else { 2 });
            assert_eq!(release.writable, !coordinator);
        }
        let none = book.involving(&AssistantInstanceId::parse("three")?);
        assert!(none.teams.is_empty() && none.releases.is_empty());
        Ok(())
    }

    #[test]
    fn a_review_covers_the_exact_change_release_and_time() -> TestResult {
        let share = Share {
            device: DeviceId::try_from_str("phone")?,
            instance: AssistantInstanceId::parse("one")?,
            binding: ContentDigest::of(b"binding"),
            expires_at: at(900)?,
            revision: revision(3)?,
            writable: true,
            creates: false,
        };
        let until = at(90)?;
        let given = review(&share, &archive(1), until)?.to_hex().to_string();
        assert!(reviewed(&share, &archive(1), until, &given)?);
        assert!(!reviewed(&share, &archive(2), until, &given)?);
        assert!(!reviewed(&share, &archive(1), at(91)?, &given)?);
        assert!(!reviewed(&share, &archive(1), until, "no review")?);
        for other in [
            Share {
                revision: revision(4)?,
                ..share.clone()
            },
            Share {
                binding: ContentDigest::of(b"other"),
                ..share
            },
        ] {
            assert!(!reviewed(&other, &archive(1), until, &given)?);
        }
        Ok(())
    }

    #[test]
    fn a_local_confirmation_is_exact() -> TestResult {
        let expected = ContentDigest::of(b"review");
        assert!(!confirmed(None, expected)?);
        assert!(confirmed(Some(&expected.to_string()), expected)?);
        assert!(matches!(
            confirmed(Some("wrong"), expected),
            Err(HostError::Denied(_))
        ));
        Ok(())
    }

    #[test]
    fn team_commands_name_their_revision_and_release() -> TestResult {
        use crate::cli::Cli;

        let accepted = |rest: &[&str]| {
            let base = ["harw", "uia", "team", "--device", "phone"];
            Cli::try_parse_from(base.iter().chain(rest)).is_ok()
        };
        for command in [
            &["group", "create", "--id", "travel", "--spec", "team.json"][..],
            &["group", "--instance", "one", "list", "--archived"],
            &["group", "show", "--id", "travel"],
            &["group", "archive", "--id", "travel", "--expected", "1"],
            &["share", "--instance", "one", "--access", "manage"],
            &["share", "--instance", "one", "--access", "off"],
        ] {
            assert!(accepted(command), "{command:?}");
        }
        for command in [
            &["group", "create", "--id", "travel"][..],
            &["group", "archive", "--id", "travel"],
            &["group", "archive", "--id", "travel", "--expected", "0"],
            &["group", "reassign", "--id", "travel", "--expected", "1"],
            &["share", "--access", "read"],
            &["share", "--instance", "one"],
        ] {
            assert!(!accepted(command), "{command:?}");
        }
        Ok(())
    }

    #[test]
    fn a_project_with_its_own_memory_is_no_place_for_a_team() -> TestResult {
        use crate::runtime_entry::memory_fixture::World;

        let world = World::new()?;
        let open = world.folder("open")?;
        let closed = world.isolated("closed")?;
        for folder in [&open, &closed] {
            harw_home::trust::trust_project(&world.home, folder)?;
        }
        for damaged in [false, true] {
            if damaged {
                world.damage_registry()?;
            }
            let found = project_root(&world.home, &project_key(&open));
            assert_eq!(found.as_deref(), Some(open.as_path()));
            assert!(project_root(&world.home, &project_key(&closed)).is_none());
        }
        Ok(())
    }
}
