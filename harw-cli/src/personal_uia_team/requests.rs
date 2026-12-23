//! The owner's permission for one assistant to ask another by itself.
//!
//! A standing permission states its terms once: the team, the pair, the
//! purpose, the tokens of each request and how many requests fit in 24 hours.
//! It lasts until it is withdrawn or expires, also over a restart or a pause.
//! For each request a grant for exactly one use is derived from it, in a
//! ledger with a reserved name. Such a grant never holds without the
//! permission itself, see [`stands`], and the recipient gets the brief alone.
//!
//! An ask-first permission carries nothing. Each request only becomes a
//! [`Wish`], a stored proposal that starts nothing. The owner sees all of it on
//! a device, and the acceptance writes one grant for exactly this work and
//! submits it. A wish that was declined, that is too old or whose permission
//! ended never starts anything any more.
//!
//! Every other permission, and each one from before the daily number existed,
//! only narrows: a request uses up one unused work grant that the owner wrote
//! for the same pair, team and kind. A standing permission can do that as well.
//!
//! Both kinds take the same path as a request that the owner wrote, so the
//! recipient makes a single model call without tools and cannot ask anyone in
//! turn.
//!
//! The number of requests is read from the ledgers, whose entries are never
//! deleted. Each request ID starts with a mark of its permission, and its rest
//! follows from the call, so the same call finds the same work again.
//!
//! The lock of the file is held from the last check of a permission until the
//! ledger has the request. A withdrawal therefore comes before a request or
//! after it, and two requests cannot share the last free place.

use std::{
    cmp::Reverse,
    ffi::OsStr,
    fs::File,
    io::{ErrorKind, Read},
    num::{NonZeroU32, NonZeroU64},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

use clap::{Args, Subcommand, ValueEnum};
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_private_regular,
    entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_job_store::StoreError;
use harw_plan::{PlanId, RevisionId, TaskId};
use harw_plan_bridge::team_contribution::{
    ASKING_PLAN, ASKING_STEP, ApprovedArtifact, ContributionApproval, ContributionRequest,
    ContributionSpec, ContributionStatus, INCIDENT_TEAM, MAX_ASKS_PER_LEDGER, MAX_TEAM_BYTES,
    MAX_TEAMS, PeerReadGrant, ReturnSchema, TeamContributionRow, TeamContributionStore, TeamError,
    TeamGrantRow, TeamHandle, TeamLedgerView, TeamPeer, WorkTerms, asking_group, asking_project,
    asking_team, contribution_handle,
};
use harw_protocol::uia::{
    ASSISTANT_BRIEF_BYTES, AssistantContributionKind, AssistantContributionResult,
    AssistantContributionSpec, AssistantCooperationChange as Change, AssistantInstanceId,
    AssistantInstanceKey, AssistantInstanceRef, AssistantRequestGrant, AssistantRequestMode,
    AssistantScope, AssistantWishState, AssistantWorkWish, CoordinatorRef, DefinitionRef,
};
use harw_session_host::{
    AssistantAdmission, HostError,
    membership::VerifiedUserMembership,
    record::RecordStore,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::UNTIL_REVOKED,
};
use harw_types::{ContentDigest, DeviceId, ItemId, NodeId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[cfg(feature = "onion-internal-probe")]
use crate::personal_uia_result::{AcceptedPeer, accepted_peers};
#[cfg(feature = "onion-internal-probe")]
use harw_protocol::uia::AssistantResultReference;
#[cfg(feature = "onion-internal-probe")]
use harw_session_store::JobStore;

use super::{
    EvidenceDirectory, LocalOwner, TeamSelection, TeamStorage, asking_plan,
    contribution::{Launch, Submission, launch, leaves_room, submit_contribution},
    free_occurrence,
    groups::{
        Asked, Assignment, Book, Decision, Draft, GrantOrigin, GrantTerms, Owner, Team, busy,
        confirmed, digest, draft, group_digest, host_error, message, mounted, occurrence_of,
        open_target, print, project_root, read_book, requested, team_limit,
    },
    matches_record, open_plan_at, open_team_plan, owner_digest, owner_root, owner_storage,
    with_retry, with_team_epoch, work_group,
};
use crate::{
    cli::GlobalArgs,
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_provision::{INVALID_CONFIRMATION, open_private},
    personal_uia_workbench::setup::{Source, identity},
    session_serve::STATE_DIR_NAME,
};

const VERSION: u8 = 1;
const FILE: &str = "requests.json";
const LOCK: &str = ".requests.lock";
const MAX_BYTES: u64 = 512 * 1024;
/// Withdrawn permissions included, because no name is used twice.
const MAX_GRANTS: usize = 64;
/// Wishes of all assistants that can wait for the owner at the same time.
const MAX_OPEN_WISHES: usize = 16;
/// Closed ones included, which have no text any more.
const MAX_WISHES: usize = 128;
/// Bounds how long a request waits for another short change of the file.
const LOCK_ATTEMPTS: u32 = 5;
const LOCK_PAUSE: Duration = Duration::from_millis(50);
/// Different sets of artifacts that one offer names.
const MAX_SETS: usize = 8;
const MAX_ANSWERS: usize = 4;
/// Begins the ID of every request that an assistant made by itself.
const REQUEST_PREFIX: &str = "peer-";
/// The time in which daily requests and wishes are counted.
const DAY: SignedDuration = SignedDuration::from_hours(24);
/// The one artifact of a request under the permission alone.
const STATEMENT: &str =
    "No file was shared for this request. Work only from the brief and state what it leaves open.";
/// How long one accepted request can wait for its start. This does not bound
/// the permission.
const REQUEST_LIFE: SignedDuration = SignedDuration::from_hours(7 * 24);
const REQUEST_WALL_SECS: NonZeroU32 = NonZeroU32::new(900).unwrap();
/// No further reserved ledger from here on, so that the owner's own teams
/// always have room for theirs.
pub(super) const MAX_LEDGERS: usize = 192;
const _: () = assert!(MAX_LEDGERS < MAX_TEAMS);

#[derive(Args, Debug)]
pub(super) struct RequestArgs {
    #[command(subcommand)]
    command: RequestCommand,
}

#[derive(Subcommand, Debug)]
enum RequestCommand {
    /// Allow it. Without a confirmation this only shows the review.
    ///
    /// `standing` states the terms once: up to `--max-requests` in any 24
    /// hours, without a further grant, until it is withdrawn or expires. The
    /// other assistant then gets the brief alone. `ask-first` has the same
    /// terms, but each request only becomes a proposal, and nothing starts
    /// until you accept it on an owner device. `one-task` allows a single
    /// request, which uses up an unused `grant` with `work` terms for the same
    /// two assistants, team and purpose.
    Allow {
        /// The assistant that may ask.
        #[arg(long)]
        instance: String,
        /// The assistant that may be asked.
        #[arg(long)]
        to: String,
        #[arg(long)]
        team: String,
        #[arg(long, value_enum)]
        purpose: Purpose,
        #[arg(long, value_enum)]
        mode: Mode,
        /// Needed for `standing` and `ask-first`, in any 24 hours. `one-task`
        /// always allows one request.
        #[arg(long)]
        max_requests: Option<NonZeroU32>,
        /// Limit of each request.
        #[arg(long)]
        max_tokens: NonZeroU64,
        /// Without it the permission lasts until it is withdrawn.
        #[arg(long)]
        expires_at: Option<Timestamp>,
        /// New name of this permission.
        #[arg(long)]
        id: String,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Withdraw a permission.
    ///
    /// Requests that it alone carried stop with it, and its open proposals end.
    /// Work that was accepted under a separate grant goes on.
    Withdraw {
        #[arg(long)]
        instance: String,
        #[arg(long)]
        id: String,
        /// Revision of the permission that this change is based on.
        #[arg(long)]
        expected: NonZeroU64,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// List the permissions of one assistant, also the withdrawn ones, and what
    /// it proposed under them.
    List {
        #[arg(long)]
        instance: String,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Purpose {
    Analysis,
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Mode {
    Standing,
    AskFirst,
    OneTask,
}

/// The assistant exactly as the owner saw it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Party {
    instance: AssistantInstanceId,
    config_revision: NonZeroU64,
    definition: DefinitionRef,
    /// What has to stay the same in a later configuration. Permissions from
    /// before this existed hold for exactly one revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<ContentDigest>,
}

impl Party {
    fn of(record: &PersonalUiaRecord) -> Self {
        Self {
            instance: record.instance.instance_id.clone(),
            config_revision: record.config_revision,
            definition: record.definition.clone(),
            binding: digest(&(
                "harw.team.request.party/v1",
                &record.coordinator_node,
                record.coordinator_key,
                &record.canonical_session,
                &record.lifecycle.host,
                record.lifecycle.minimum_epoch,
                &record.model_route,
                &record.profile_policy,
            ))
            .ok(),
        }
    }

    /// Whether the owner still means this assistant. A pause and its end
    /// raise the revision and nothing else. Another model, session, host,
    /// coordinator or persona ends the permission.
    fn covers(&self, record: &PersonalUiaRecord) -> bool {
        let present = Self::of(record);
        self.instance == present.instance
            && self.definition == present.definition
            && (self.config_revision == present.config_revision
                || (self.binding.is_some()
                    && self.binding == present.binding
                    && self.config_revision < present.config_revision))
    }

    /// Whether a repeated change names the assistant of this stored row, which
    /// can be older than the binding.
    fn repeats(&self, other: &Self) -> bool {
        self.instance == other.instance
            && self.config_revision == other.config_revision
            && self.definition == other.definition
            && (self.binding.is_none() || self.binding == other.binding)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    id: String,
    revision: NonZeroU64,
    group: String,
    from: Party,
    to: Party,
    purpose: AssistantContributionKind,
    mode: AssistantRequestMode,
    max_requests: NonZeroU32,
    max_tokens: NonZeroU64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<Timestamp>,
    revoked: bool,
    /// The number counts per 24 hours, and no request needs a grant of its
    /// own. False for older permissions, because the owner gave them when
    /// every request still needed one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    daily: bool,
    /// Each request only becomes a wish. The number counts wishes per 24 hours.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ask_first: bool,
}

impl Stored {
    fn current(&self, now: Timestamp) -> bool {
        !self.revoked && self.expires_at.is_none_or(|end| now < end)
    }

    /// The change that this permission was created with.
    fn terms(&self) -> Change {
        Change::AllowRequests {
            id: self.id.clone(),
            group: self.group.clone(),
            to: self.to.instance.clone(),
            purpose: self.purpose,
            mode: self.mode,
            max_requests: self.max_requests,
            max_tokens: self.max_tokens,
            expires_at: self.expires_at,
            daily: self.daily,
            ask_first: self.ask_first,
        }
    }

    /// The requests that count against the permission are those after this
    /// time. None means all of them.
    fn counted_since(&self, now: Timestamp) -> Option<Timestamp> {
        (self.daily || self.ask_first).then(|| day_before(now))
    }

    fn listed(&self, used: Option<u32>) -> AssistantRequestGrant {
        AssistantRequestGrant {
            id: self.id.clone(),
            revision: self.revision,
            group: self.group.clone(),
            from: self.from.instance.clone(),
            to: self.to.instance.clone(),
            purpose: self.purpose,
            mode: self.mode,
            max_requests: self.max_requests,
            max_tokens: self.max_tokens,
            expires_at: self.expires_at,
            daily: self.daily,
            ask_first: self.ask_first,
            revoked: self.revoked,
            used,
        }
    }
}

fn day_before(now: Timestamp) -> Timestamp {
    now.checked_sub(DAY).unwrap_or(Timestamp::MIN)
}

/// One request that waits for the owner, or what became of it. It carries no
/// authority. Its text is kept only while it is open.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Wish {
    id: ContentDigest,
    request_id: String,
    /// Name of its ask-first permission.
    permission: String,
    revision: NonZeroU64,
    group: String,
    from: Party,
    to: Party,
    purpose: AssistantContributionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    brief: Option<String>,
    max_tokens: NonZeroU64,
    wall_secs: NonZeroU32,
    asked_at: Timestamp,
    expires_at: Timestamp,
    state: AssistantWishState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contribution: Option<ContentDigest>,
}

fn wish_id(request_id: &str) -> Result<ContentDigest, HostError> {
    digest(&("harw.team.wish/v1", request_id))
}

impl Wish {
    /// The grant that its acceptance needs. Nothing but the fixed statement is
    /// shared beside the brief.
    pub(super) fn terms<'a>(&'a self, brief: &'a str) -> GrantTerms<'a> {
        GrantTerms {
            origin: GrantOrigin::Wish,
            request_id: &self.request_id,
            group: &self.group,
            recipient: &self.to.instance,
            kind: self.purpose,
            text: STATEMENT,
            brief,
            step: None,
            results: &[],
            max_tokens: self.max_tokens,
            wall_secs: self.wall_secs,
            expires_at: self.expires_at,
        }
    }

    pub(super) fn brief(&self) -> Option<&str> {
        self.brief.as_deref()
    }

    /// The request that this wish became.
    pub(super) fn accepted(&self, views: &[TeamLedgerView]) -> Option<ContributionRequest> {
        let (_, row) = earlier(views, &self.request_id)?;
        row.work.as_ref()?;
        Some(row.receipt.request.clone())
    }

    fn open(&self) -> bool {
        self.state == AssistantWishState::Open
    }

    fn closed(&self, state: AssistantWishState, contribution: Option<ContentDigest>) -> Self {
        Self {
            revision: self.revision.saturating_add(1),
            brief: None,
            state,
            contribution,
            ..self.clone()
        }
    }

    fn listed(&self) -> AssistantWorkWish {
        AssistantWorkWish {
            id: self.id.to_string(),
            revision: self.revision,
            permission: self.permission.clone(),
            group: self.group.clone(),
            from: self.from.instance.clone(),
            to: self.to.instance.clone(),
            purpose: self.purpose,
            brief: self.brief.clone(),
            max_tokens: self.max_tokens,
            wall_secs: self.wall_secs,
            asked_at: self.asked_at,
            expires_at: self.expires_at,
            state: self.state,
            contribution: self.contribution.map(|id| id.to_string()),
        }
    }
}

/// All permissions of one owner, and what was asked for under them.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Requests {
    version: u8,
    owner: AssistantScope,
    grants: Vec<Stored>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    wishes: Vec<Wish>,
}

impl Requests {
    fn empty(owner: &AssistantScope) -> Self {
        Self {
            version: VERSION,
            owner: owner.clone(),
            grants: Vec::new(),
            wishes: Vec::new(),
        }
    }

    fn valid_for(&self, owner: &AssistantScope) -> bool {
        self.version == VERSION
            && self.owner == *owner
            && self.grants.len() <= MAX_GRANTS
            && self.grants.iter().enumerate().all(|(index, row)| {
                row.terms().validate().is_ok()
                    && row.from.instance != row.to.instance
                    && !self.grants[..index].iter().any(|other| other.id == row.id)
            })
            && self.wishes.len() <= MAX_WISHES
            && self.wishes.iter().filter(|wish| wish.open()).count() <= MAX_OPEN_WISHES
            && self.wishes.iter().enumerate().all(|(index, wish)| {
                self.belongs(wish) && !self.wishes[..index].iter().any(|other| other.id == wish.id)
            })
    }

    /// Whether a stored wish fits its permission and its own state.
    fn belongs(&self, wish: &Wish) -> bool {
        let named = self.grants.iter().find(|row| row.id == wish.permission);
        wish_id(&wish.request_id).is_ok_and(|id| id == wish.id)
            && named.is_some_and(|row| {
                row.ask_first
                    && row.group == wish.group
                    && row.from.instance == wish.from.instance
                    && row.to.instance == wish.to.instance
                    && row.purpose == wish.purpose
                    && wish.max_tokens <= row.max_tokens
                    && mark(&self.owner, &row.id)
                        .is_ok_and(|mark| wish.request_id.starts_with(&prefix(&mark)))
            })
            && wish.wall_secs <= REQUEST_WALL_SECS
            && wish.asked_at < wish.expires_at
            && wish.brief.is_some() == wish.open()
            && wish
                .brief
                .as_ref()
                .is_none_or(|brief| brief.len() <= ASSISTANT_BRIEF_BYTES)
            && (wish.contribution.is_none() || wish.state == AssistantWishState::Accepted)
    }

    /// A wish as it stands now. The ledger decides whether it was accepted,
    /// also if that could not be noted here. An open one ends with its time or
    /// its permission.
    fn present(&self, wish: &Wish, views: &[TeamLedgerView], now: Timestamp) -> Wish {
        if !wish.open() {
            return wish.clone();
        }
        let accepted = earlier(views, &wish.request_id).filter(|(_, row)| row.work.is_some());
        if let Some((_, row)) = accepted {
            return wish.closed(AssistantWishState::Accepted, Some(row.id));
        }
        let mut grants = self.grants.iter();
        let allowed = grants.any(|row| row.id == wish.permission && row.current(now));
        if allowed && now < wish.expires_at {
            wish.clone()
        } else {
            wish.closed(AssistantWishState::Ended, None)
        }
    }

    /// Bring all wishes up to date and forget closed ones that no longer count
    /// and could not be asked for again.
    fn refresh(&mut self, views: &[TeamLedgerView], now: Timestamp) {
        let day = day_before(now);
        let mut wishes: Vec<Wish> = self
            .wishes
            .iter()
            .map(|wish| self.present(wish, views, now))
            .filter(|wish| wish.open() || wish.asked_at > day || wish.expires_at > now)
            .collect();
        while wishes.len() >= MAX_WISHES {
            let oldest = wishes
                .iter()
                .enumerate()
                .filter(|(_, wish)| !wish.open() && wish.asked_at <= day)
                .min_by_key(|(_, wish)| wish.asked_at)
                .map(|(index, _)| index);
            let Some(index) = oldest else {
                break;
            };
            wishes.remove(index);
        }
        self.wishes = wishes;
    }

    fn open_wishes(&self, views: &[TeamLedgerView], now: Timestamp) -> usize {
        let present = self
            .wishes
            .iter()
            .map(|wish| self.present(wish, views, now));
        present.filter(Wish::open).count()
    }

    /// How much of its number a permission has used, or for a wish asked for.
    fn count(&self, row: &Stored, mark: &str, views: &[TeamLedgerView], now: Timestamp) -> u32 {
        let since = row.counted_since(now);
        if !row.ask_first {
            return used(views, mark, since);
        }
        let asked = self
            .wishes
            .iter()
            .filter(|wish| wish.permission == row.id)
            .filter(|wish| since.is_none_or(|since| wish.asked_at > since));
        u32::try_from(asked.count()).unwrap_or(u32::MAX)
    }
}

fn damaged() -> HostError {
    HostError::Storage("The permissions to ask another assistant cannot be read.".into())
}

/// A missing file means that nothing was ever allowed.
fn read(directory: &File, owner: &AssistantScope) -> Result<Requests, HostError> {
    let fd = directory.as_fd();
    let path = Path::new(FILE);
    match entry_type_at(fd, path)? {
        None => return Ok(Requests::empty(owner)),
        Some(EntryType::File) => {}
        Some(_) => return Err(damaged()),
    }
    let file = open_beneath(fd, path, OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() > MAX_BYTES {
        return Err(damaged());
    }
    let mut bytes = Vec::new();
    (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(damaged());
    }
    let requests: Requests = serde_json::from_slice(&bytes).map_err(|_| damaged())?;
    requests
        .valid_for(owner)
        .then_some(requests)
        .ok_or_else(damaged)
}

fn stored(owner: &Owner<'_>) -> Result<Requests, HostError> {
    match owner.root(false)? {
        Some((directory, _)) => read(&directory, owner.scope),
        None => Ok(Requests::empty(owner.scope)),
    }
}

/// Exclusive for every change of the file and for every request.
struct Held<'a> {
    directory: &'a File,
    lock: File,
}

impl<'a> Held<'a> {
    fn open(directory: &'a File) -> Result<Self, HostError> {
        let fd = directory.as_fd();
        let path = Path::new(LOCK);
        if entry_type_at(fd, path)?.is_some_and(|kind| kind != EntryType::File) {
            return Err(damaged());
        }
        let mode = OpenMode {
            create: true,
            ..OpenMode::read_write()
        };
        let lock = open_beneath(fd, path, mode)?;
        ensure_private_regular(&lock)?;
        lock.try_lock().map_err(|_| busy())?;
        let held = Self { directory, lock };
        held.pinned()?.then_some(held).ok_or_else(damaged)
    }

    /// As [`Self::open`], for a caller that can wait a moment.
    fn open_soon(directory: &'a File) -> Result<Self, HostError> {
        for _ in 1..LOCK_ATTEMPTS {
            match Self::open(directory) {
                Err(HostError::Busy(_)) => std::thread::sleep(LOCK_PAUSE),
                result => return result,
            }
        }
        Self::open(directory)
    }

    fn pinned(&self) -> std::io::Result<bool> {
        Ok(self.lock.metadata()?.nlink() == 1
            && same_file_at(self.directory.as_fd(), Path::new(LOCK), &self.lock)?)
    }

    /// `live` is checked again after the temporary file was written.
    fn save(&self, requests: &Requests, live: &dyn Fn() -> bool) -> Result<(), HostError> {
        if !requests.valid_for(&requests.owner) {
            return Err(damaged());
        }
        let bytes = serde_json::to_vec(requests).map_err(|_| damaged())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(damaged());
        }
        let outcome = write_atomic_at_checked(
            self.directory.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
            || {
                if !self.pinned()? || !live() {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                Ok(())
            },
        )
        .map_err(|error| match error.kind() {
            ErrorKind::PermissionDenied => HostError::Revoked,
            _ => HostError::Storage(
                "The permissions to ask another assistant cannot be written.".into(),
            ),
        })?;
        match outcome {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "The state of the permissions is unclear. Read them again.".into(),
            )),
        }
    }
}

/// Identifies one permission in request IDs and tool names.
fn mark(owner: &AssistantScope, id: &str) -> Result<String, HostError> {
    Ok(digest(&("harw.team.request/v1", owner, id))?.to_string())
}

fn prefix(mark: &str) -> String {
    format!("{REQUEST_PREFIX}{}-", &mark[..16])
}

pub(crate) fn purpose_name(purpose: AssistantContributionKind) -> &'static str {
    match purpose {
        AssistantContributionKind::Analysis => "analysis",
        AssistantContributionKind::Review => "review",
        AssistantContributionKind::VerifyArtifact => "check",
    }
}

fn tool_name(mark: &str, purpose: AssistantContributionKind) -> String {
    format!("peer_{}_{}", purpose_name(purpose), &mark[..12])
}

/// The same call in the same message always has the same ID.
fn request_id(
    mark: &str,
    message: &ItemId,
    tool: &str,
    brief: &str,
    artifacts: &[ContentDigest],
) -> Result<String, HostError> {
    let mut names: Vec<String> = artifacts.iter().map(ToString::to_string).collect();
    names.sort();
    let call = digest(&("harw.team.request.call/v1", message, tool, brief, names))?.to_string();
    Ok(format!("{}{}", prefix(mark), &call[..40]))
}

fn asked_as(row: &TeamContributionRow) -> Option<&str> {
    let spec = row.receipt.request.work.as_deref()?;
    Some(&spec.request_id)
}

/// The requests under this permission, all of them or those after `since`. One
/// at an unknown time counts.
fn used(views: &[TeamLedgerView], mark: &str, since: Option<Timestamp>) -> u32 {
    let prefix = prefix(mark);
    let count = views
        .iter()
        .flat_map(|view| &view.contributions)
        .filter(|row| asked_as(row).is_some_and(|id| id.starts_with(&prefix)))
        .filter(|row| {
            since.is_none_or(|since| row.updated_at.is_none_or(|updated_at| updated_at > since))
        })
        .count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Every permission of the owner with its use, and every wish.
pub(super) fn listed(
    owner: &Owner<'_>,
    views: &[TeamLedgerView],
    now: Timestamp,
) -> Result<(Vec<AssistantRequestGrant>, Vec<AssistantWorkWish>), HostError> {
    let requests = stored(owner)?;
    let grants = requests
        .grants
        .iter()
        .map(|row| {
            let mark = mark(owner.scope, &row.id)?;
            Ok(row.listed(Some(requests.count(row, &mark, views, now))))
        })
        .collect::<Result<_, HostError>>()?;
    Ok((grants, wishes(&requests, views, now)))
}

/// The open wishes first, then the newest.
fn wishes(requests: &Requests, views: &[TeamLedgerView], now: Timestamp) -> Vec<AssistantWorkWish> {
    let mut rows: Vec<Wish> = requests
        .wishes
        .iter()
        .map(|wish| requests.present(wish, views, now))
        .collect();
    rows.sort_by(|a, b| {
        b.open()
            .cmp(&a.open())
            .then_with(|| b.asked_at.cmp(&a.asked_at))
            .then_with(|| a.request_id.cmp(&b.request_id))
    });
    rows.iter()
        .map(|wish| AssistantWorkWish {
            // Another process may have stored it after `now` was read.
            asked_at: wish.asked_at.min(now),
            ..wish.listed()
        })
        .collect()
}

/// Both assistants as they are now. None if one is not an active assistant
/// here, or if the recipient has no model of its own for the work.
fn parties(
    owner: &Owner<'_>,
    from: &PersonalUiaRecord,
    change: &Change,
) -> Result<Option<(PersonalUiaRecord, PersonalUiaRecord)>, HostError> {
    let Change::AllowRequests { to, .. } = change else {
        return Ok(None);
    };
    let pair = [&from.instance.instance_id, to];
    let Some(records) = owner.assistants(pair.into_iter())? else {
        return Ok(None);
    };
    Ok(match <[PersonalUiaRecord; 2]>::try_from(records) {
        Ok([asking, asked])
            if asking == *from
                && asking.is_active()
                && asked.is_active()
                && asked.model_route.is_some() =>
        {
            Some((asking, asked))
        }
        _ => None,
    })
}

fn settle(
    requests: &Requests,
    book: &Book,
    from: &AssistantInstanceId,
    change: &Change,
    parties: Option<&(Party, Party)>,
    now: Timestamp,
) -> Decision {
    let (Change::AllowRequests { id, .. } | Change::WithdrawRequests { id, .. }) = change else {
        return Decision::Protected;
    };
    let present = requests.grants.iter().find(|row| row.id == *id);
    let allowed = match change {
        Change::WithdrawRequests { expected, .. } => {
            let Some(row) = present.filter(|row| row.from.instance == *from) else {
                return Decision::Conflict(None);
            };
            if row.revision.get() != *expected {
                let done = row.revoked && expected.checked_add(1) == Some(row.revision.get());
                return if done {
                    Decision::Done
                } else {
                    Decision::Conflict(Some(row.revision.get()))
                };
            }
            !row.revoked
        }
        Change::AllowRequests {
            group,
            to,
            purpose,
            expires_at,
            ..
        } => {
            if let Some(row) = present {
                let same = row.from.instance == *from
                    && row.revision == NonZeroU64::MIN
                    && row.terms() == *change
                    && parties
                        .is_none_or(|(from, to)| row.from.repeats(from) && row.to.repeats(to));
                return if same {
                    Decision::Done
                } else {
                    Decision::Conflict(Some(row.revision.get()))
                };
            }
            let member = |team: &Team, instance: &AssistantInstanceId| {
                let mut members = team.content.members.iter();
                members.any(|member| member.instance == *instance)
            };
            parties.is_some()
                && to != from
                && requests.grants.len() < MAX_GRANTS
                && expires_at.is_none_or(|end| now < end)
                && book.team(group).is_some_and(|team| {
                    !team.archived
                        && team.content.deadline > now
                        && member(team, from)
                        && member(team, to)
                })
                && !requests.grants.iter().any(|row| {
                    row.current(now)
                        && row.from.instance == *from
                        && row.to.instance == *to
                        && row.purpose == *purpose
                })
        }
        _ => false,
    };
    if allowed {
        Decision::Ready
    } else {
        Decision::Protected
    }
}

/// `from` is the assistant over which the change came.
pub(super) fn decide(
    owner: &Owner<'_>,
    book: &Book,
    from: &PersonalUiaRecord,
    change: &Change,
    now: Timestamp,
) -> Result<Decision, HostError> {
    let parties = parties(owner, from, change)?;
    let parties = parties
        .as_ref()
        .map(|(from, to)| (Party::of(from), Party::of(to)));
    let from = &from.instance.instance_id;
    Ok(settle(
        &stored(owner)?,
        book,
        from,
        change,
        parties.as_ref(),
        now,
    ))
}

/// Perform a decided change in memory.
fn advance(
    requests: &mut Requests,
    change: &Change,
    parties: Option<(Party, Party)>,
) -> Result<(), HostError> {
    match change {
        Change::AllowRequests {
            id,
            group,
            purpose,
            mode,
            max_requests,
            max_tokens,
            expires_at,
            daily,
            ask_first,
            ..
        } => {
            let (from, to) = parties.ok_or(HostError::Revoked)?;
            requests.grants.push(Stored {
                id: id.clone(),
                revision: NonZeroU64::MIN,
                group: group.clone(),
                from,
                to,
                purpose: *purpose,
                mode: *mode,
                max_requests: *max_requests,
                max_tokens: *max_tokens,
                expires_at: *expires_at,
                revoked: false,
                daily: *daily,
                ask_first: *ask_first,
            });
        }
        Change::WithdrawRequests { id, .. } => {
            let row = requests
                .grants
                .iter_mut()
                .find(|row| row.id == *id)
                .ok_or(HostError::Revoked)?;
            row.revision = row.revision.checked_add(1).ok_or(HostError::Revoked)?;
            row.revoked = true;
            for wish in &mut requests.wishes {
                if wish.permission == *id && wish.open() {
                    *wish = wish.closed(AssistantWishState::Ended, None);
                }
            }
        }
        _ => return Err(HostError::Revoked),
    }
    Ok(())
}

/// What a change of a wish means now, with the wish that it names. An accepted
/// or declined one is the result of the same change made before.
fn settle_wish(
    requests: &Requests,
    book: &Book,
    views: &[TeamLedgerView],
    from: &AssistantInstanceId,
    change: &Change,
    now: Timestamp,
) -> (Decision, Option<Wish>) {
    let (id, expected, wanted) = match change {
        Change::AcceptWish { id, expected } => (id, *expected, AssistantWishState::Accepted),
        Change::DeclineWish { id, expected } => (id, *expected, AssistantWishState::Declined),
        _ => return (Decision::Protected, None),
    };
    let mut wishes = requests.wishes.iter();
    let Some(wish) = wishes.find(|wish| wish.id.to_string() == *id && wish.from.instance == *from)
    else {
        return (Decision::Conflict(None), None);
    };
    let wish = requests.present(wish, views, now);
    let revision = wish.revision.get();
    let conflict = || (Decision::Conflict(Some(revision)), None);
    if wish.state == wanted && expected.checked_add(1) == Some(revision) {
        return (Decision::Done, Some(wish));
    }
    if !wish.open() || revision != expected {
        return conflict();
    }
    if wanted == AssistantWishState::Declined {
        // An interrupted acceptance reached the ledger, so it can only go on.
        if earlier(views, &wish.request_id).is_some() {
            return conflict();
        }
        return (Decision::Ready, Some(wish));
    }
    let mut grants = requests.grants.iter();
    let open = grants.any(|row| {
        row.id == wish.permission && row.ask_first && row.current(now) && group_open(row, book, now)
    });
    if open {
        (Decision::Ready, Some(wish))
    } else {
        (Decision::Protected, None)
    }
}

/// As [`settle_wish`], with both assistants as they are now. `from` is the
/// assistant over which the change came.
pub(super) fn decide_wish(
    owner: &Owner<'_>,
    book: &Book,
    from: &PersonalUiaRecord,
    change: &Change,
    views: &[TeamLedgerView],
    now: Timestamp,
) -> Result<(Decision, Option<Wish>), HostError> {
    let requests = stored(owner)?;
    let instance = &from.instance.instance_id;
    let (decision, wish) = settle_wish(&requests, book, views, instance, change, now);
    let Some(asked) = wish
        .as_ref()
        .filter(|_| decision == Decision::Ready && matches!(change, Change::AcceptWish { .. }))
    else {
        return Ok((decision, wish));
    };
    let records = owner.assistants([instance, &asked.to.instance].into_iter())?;
    let catalog = owner.catalog()?;
    let open = |record: &PersonalUiaRecord| catalog.require_new_work(record).is_ok();
    let mut grants = requests.grants.iter();
    let permission = grants.find(|row| row.id == asked.permission);
    let same = match (records.as_deref(), permission) {
        (Some([asking, to]), Some(row)) => {
            asking == from
                && unchanged(row, asking, to, &open)
                && asked.from.covers(asking)
                && asked.to.covers(to)
        }
        _ => false,
    };
    Ok(if same {
        (decision, wish)
    } else {
        (Decision::Protected, None)
    })
}

/// Accept one wish. `admit` writes the grant and submits the work for the
/// request ID of the wish. The permission and the wish cannot change
/// meanwhile. None if nothing was accepted.
pub(super) fn accept(
    owner: &Owner<'_>,
    from: &PersonalUiaRecord,
    change: &Change,
    now: Timestamp,
    admit: &mut dyn FnMut(&str) -> Result<Option<ContributionRequest>, HostError>,
) -> Result<Option<ContributionRequest>, HostError> {
    let Some((directory, _)) = owner.root(false)? else {
        return Ok(None);
    };
    let held = Held::open(&directory)?;
    let views = owner.views(now)?;
    let (Decision::Ready, Some(wish)) =
        decide_wish(owner, &owner.book()?, from, change, &views, now)?
    else {
        return Ok(None);
    };
    let Some(request) = admit(&wish.request_id)? else {
        return Ok(None);
    };
    let note = || -> Result<(), HostError> {
        let handle = request.handle().map_err(host_error)?;
        let mut requests = read(&directory, owner.scope)?;
        let mut wishes = requests.wishes.iter_mut();
        let row = wishes.find(|row| row.id == wish.id).ok_or_else(damaged)?;
        *row = wish.closed(AssistantWishState::Accepted, Some(handle));
        // The work is accepted, whatever happened to the visit since.
        held.save(&requests, &|| true)
    };
    if note().is_err() {
        // The ledger has the request, which counts as the acceptance.
        tracing::warn!("an accepted request between assistants was not noted");
    }
    Ok(Some(request))
}

/// Decline one wish. False if it changed meanwhile and nothing was written. A
/// grant that an interrupted acceptance left behind ends first.
pub(super) fn decline(
    owner: &Owner<'_>,
    from: &PersonalUiaRecord,
    change: &Change,
    now: Timestamp,
    live: &dyn Fn() -> bool,
) -> Result<bool, HostError> {
    let Some((directory, _)) = owner.root(false)? else {
        return Ok(false);
    };
    let held = Held::open(&directory)?;
    let views = owner.views(now)?;
    let book = owner.book()?;
    let instance = &from.instance.instance_id;
    let mut requests = read(&directory, owner.scope)?;
    let (Decision::Ready, Some(wish)) =
        settle_wish(&requests, &book, &views, instance, change, now)
    else {
        return Ok(false);
    };
    let occurrence = occurrence_of(
        owner.scope,
        GrantOrigin::Wish,
        &wish.group,
        &wish.request_id,
    )?;
    if let Some(store) = owner.ledger()? {
        for view in &views {
            if !book.granted_in(&view.team_id, &wish.group) {
                continue;
            }
            for row in &view.grants {
                if row.grant.occurrence == occurrence && !row.grant.revoked {
                    let handle = TeamHandle {
                        owner: owner.scope,
                        team_id: &view.team_id,
                        id: row.id,
                        expected: row.grant.revision,
                    };
                    store.revoke_grant(&handle, live).map_err(host_error)?;
                }
            }
        }
    }
    let mut wishes = requests.wishes.iter_mut();
    let row = wishes.find(|row| row.id == wish.id).ok_or_else(damaged)?;
    *row = wish.closed(AssistantWishState::Declined, None);
    held.save(&requests, live)?;
    Ok(true)
}

/// False if something changed meanwhile and nothing was written. The caller
/// holds no lock of this file.
pub(super) fn write(
    owner: &Owner<'_>,
    from: &PersonalUiaRecord,
    change: &Change,
    now: Timestamp,
    live: &dyn Fn() -> bool,
) -> Result<bool, HostError> {
    let Some((directory, _)) = owner.root(false)? else {
        return Ok(false);
    };
    let held = Held::open(&directory)?;
    let mut requests = read(&directory, owner.scope)?;
    let records = parties(owner, from, change)?;
    let parties = records
        .as_ref()
        .map(|(from, to)| (Party::of(from), Party::of(to)));
    let decision = settle(
        &requests,
        &owner.book()?,
        &from.instance.instance_id,
        change,
        parties.as_ref(),
        now,
    );
    if decision != Decision::Ready {
        return Ok(false);
    }
    // So that a withdrawal does not end a wish that was accepted. It must also
    // work while the ledgers cannot be read.
    if let Ok(views) = owner.views(now) {
        requests.refresh(&views, now);
    }
    advance(&mut requests, change, parties)?;
    match &records {
        Some((from, to)) => owner
            .catalog()?
            .with_exact_records(&[from, to], || held.save(&requests, live))?,
        // A withdrawal also has to work for an assistant that changed.
        None => held.save(&requests, live)?,
    }
    if let Change::WithdrawRequests { id, .. } = change
        && end_derived(owner, id, now).is_err()
    {
        // None of these grants holds without the permission.
        tracing::warn!("a grant of a withdrawn permission was not marked as revoked");
    }
    Ok(true)
}

/// Revoke the grants derived for open work of this permission, so that the
/// work shows why it stopped. Grants that the owner wrote stay as they are.
fn end_derived(owner: &Owner<'_>, id: &str, now: Timestamp) -> Result<(), HostError> {
    let Some(store) = owner.ledger()? else {
        return Ok(());
    };
    let prefix = prefix(&mark(owner.scope, id)?);
    let views = store.ledgers(owner.scope, now).map_err(host_error)?;
    let mut ended = Ok(());
    for (view, row) in derived_for(&views, &prefix) {
        let revoked = store.revoke_grant(
            &TeamHandle {
                owner: owner.scope,
                team_id: &view.team_id,
                id: row.id,
                expected: row.grant.revision,
            },
            &|| true,
        );
        if let Err(error) = revoked {
            ended = Err(host_error(error));
        }
    }
    ended
}

/// The derived grants with open work whose request ID begins like this.
fn derived_for<'v>(
    views: &'v [TeamLedgerView],
    prefix: &str,
) -> Vec<(&'v TeamLedgerView, &'v TeamGrantRow)> {
    let open = |view: &TeamLedgerView, granted: &TeamGrantRow| {
        contribution_handle(&granted.grant).is_ok_and(|id| {
            view.contributions.iter().any(|row| {
                row.id == id
                    && matches!(
                        row.receipt.status,
                        ContributionStatus::Admitted | ContributionStatus::Pending
                    )
                    && asked_as(row).is_some_and(|id| id.starts_with(prefix))
            })
        })
    };
    views
        .iter()
        .filter(|view| asking_group(&view.team_id).is_some())
        .flat_map(|view| view.grants.iter().map(move |row| (view, row)))
        .filter(|&(view, row)| !row.grant.revoked && open(view, row))
        .collect()
}

enum Step {
    List,
    Change(Change, Option<String>),
}

impl RequestCommand {
    fn into_step(self) -> Result<(String, Step), String> {
        let (instance, step) = match self {
            Self::List { instance } => return Ok((instance, Step::List)),
            Self::Withdraw {
                instance,
                id,
                expected,
                confirm,
            } => {
                let expected = expected.get();
                let change = Change::WithdrawRequests { id, expected };
                (instance, Step::Change(change, confirm))
            }
            Self::Allow {
                instance,
                to,
                team,
                purpose,
                mode,
                max_requests,
                max_tokens,
                expires_at,
                id,
                confirm,
            } => {
                let max_requests = match (mode, max_requests) {
                    (_, Some(limit)) => limit,
                    (Mode::OneTask, None) => NonZeroU32::MIN,
                    (Mode::Standing | Mode::AskFirst, None) => {
                        return Err(
                            "A standing or ask-first permission needs --max-requests.".into()
                        );
                    }
                };
                let change = Change::AllowRequests {
                    id,
                    group: team,
                    to: AssistantInstanceId::parse(&to)
                        .map_err(|_| "Invalid assistant instance ID.")?,
                    purpose: match purpose {
                        Purpose::Analysis => AssistantContributionKind::Analysis,
                        Purpose::Review => AssistantContributionKind::Review,
                    },
                    mode: match mode {
                        Mode::Standing | Mode::AskFirst => AssistantRequestMode::Standing,
                        Mode::OneTask => AssistantRequestMode::OneTask,
                    },
                    max_requests,
                    max_tokens,
                    expires_at,
                    daily: mode == Mode::Standing,
                    ask_first: mode == Mode::AskFirst,
                };
                (instance, Step::Change(change, confirm))
            }
        };
        if let Step::Change(change, _) = &step {
            change.validate().map_err(|_| {
                "Invalid permission. `one-task` allows exactly one request, `standing` and `ask-first` 2 to 100 in any 24 hours, and each has at most 1000000 tokens."
            })?;
        }
        Ok((instance, step))
    }
}

pub(super) fn execute(
    global: &GlobalArgs,
    home: &Path,
    profile: &str,
    device: &DeviceId,
    args: RequestArgs,
) -> Result<(), String> {
    let (instance, step) = args.command.into_step()?;
    let target = open_target(home, profile, device, Some(&instance))?;
    let output = target
        .with_current_catalog(|_, record| {
            let records = RecordStore::new(&target.remote_dir().join("host"));
            let epoch = records.durable_epoch()?;
            with_team_epoch(target.remote_dir(), &records, epoch, false, || {
                let owner = Owner::local(home, &target, record, epoch)?;
                match &step {
                    Step::List => list(&owner, record),
                    Step::Change(change, confirm) => {
                        if matches!(change, Change::AllowRequests { .. }) {
                            require_delegate_owner(target.remote_dir(), target.member())?;
                        }
                        apply(&owner, record, change, confirm.as_deref())
                    }
                }
            })
        })
        .map_err(message)?;
    print(global, output)
}

fn list(owner: &Owner<'_>, record: &PersonalUiaRecord) -> Result<Value, HostError> {
    let requests = stored(owner)?;
    let now = Timestamp::now();
    let views = owner.views(now).ok();
    let rows = requests
        .grants
        .iter()
        .filter(|row| row.from.instance == record.instance.instance_id)
        .map(|row| {
            let mark = mark(owner.scope, &row.id)?;
            let used = views
                .as_deref()
                .map(|views| requests.count(row, &mark, views, now));
            let mut shown = json!(row.listed(used));
            // Both count `max_requests` and `used` per 24 hours.
            shown["daily"] = json!(row.daily);
            shown["ask_first"] = json!(row.ask_first);
            Ok(shown)
        })
        .collect::<Result<Vec<_>, HostError>>()?;
    // Null if the ledgers cannot be read, because they decide what was accepted.
    let proposals = views.as_deref().map(|views| {
        let mut rows = wishes(&requests, views, now);
        rows.retain(|wish| wish.from == record.instance.instance_id);
        rows
    });
    Ok(json!({ "requests": rows, "proposals": proposals }))
}

const DAILY: &str = "Up to `max_requests` requests in any 24 hours, without a further grant, until you withdraw this permission or it expires. If you also wrote a grant for these two assistants, a request can use it with its artifacts. The limits and the end of the team still apply.";
const ASK_FIRST: &str = "Up to `max_requests` proposals in any 24 hours, until you withdraw this permission or it expires. Each request only becomes a proposal. Nothing starts until you accept exactly this proposal on an owner device that manages the team, and one that you decline or leave for too long ends. The limits and the end of the team still apply.";
const SINGLE: &str = "Each request uses up one separate grant with work terms.";

fn denied(text: &str) -> HostError {
    HostError::Denied(text.into())
}

fn apply(
    owner: &Owner<'_>,
    record: &PersonalUiaRecord,
    change: &Change,
    confirm: Option<&str>,
) -> Result<Value, HostError> {
    let now = Timestamp::now();
    match decide(owner, &owner.book()?, record, change, now)? {
        Decision::Ready => {}
        Decision::Done if confirm.is_some() => {
            return Ok(json!({"state": "unchanged", "change": change}));
        }
        Decision::Done | Decision::Conflict(_) => {
            return Err(denied(
                "The permission does not exist at this revision, or its name is already used. List the permissions first.",
            ));
        }
        Decision::Protected => {
            return Err(denied(
                "This change is refused. Both assistants must be active members of a team that is not archived and whose deadline is ahead, the asked one needs a model of its own, an end must be ahead, and only one permission for the same assistants and purpose can be open.",
            ));
        }
    }
    let review = || -> Result<ContentDigest, HostError> {
        let id = match change {
            Change::AllowRequests { id, .. } | Change::WithdrawRequests { id, .. } => id,
            _ => return Err(HostError::Revoked),
        };
        let requests = stored(owner)?;
        digest(&(
            "harw.team.request.review/v1",
            owner.scope,
            owner.epoch,
            &record.instance.instance_id,
            change,
            parties(owner, record, change)?,
            requests.grants.iter().find(|row| row.id == *id),
        ))
    };
    let expected = review()?;
    if !confirmed(confirm, expected)? {
        let mut preview = json!({
            "state": "preview", "from": record.instance.instance_id, "change": change,
            "confirmation": expected,
        });
        if let Some((_, to)) = parties(owner, record, change)? {
            let (brief_alone, meaning) = match change {
                Change::AllowRequests { daily: true, .. } => (true, DAILY),
                Change::AllowRequests {
                    ask_first: true, ..
                } => (true, ASK_FIRST),
                _ => (false, SINGLE),
            };
            preview["recipient_model"] = json!(to.model_route);
            preview["disclosure"] = json!({
                "recipient_model_receives": if brief_alone {
                    json!(["brief"])
                } else {
                    json!(["brief", "artifacts_of_the_used_grant"])
                },
                "asking_assistant_receives": "The answer enters its conversation and goes to its model.",
            });
            preview["meaning"] = json!(meaning);
        }
        return Ok(preview);
    }
    // The lock is taken only here, so the review is compared once more.
    let same = || review().is_ok_and(|present| present == expected);
    if !write(owner, record, change, now, &same)? {
        return Err(denied(INVALID_CONFIRMATION));
    }
    Ok(json!({"state": "applied", "from": record.instance.instance_id, "change": change}))
}

/// Whether both assistants are still the approved ones. `open` tells whether
/// an assistant accepts new work.
fn unchanged(
    row: &Stored,
    from: &PersonalUiaRecord,
    to: &PersonalUiaRecord,
    open: &dyn Fn(&PersonalUiaRecord) -> bool,
) -> bool {
    row.from.covers(from)
        && row.to.covers(to)
        && to.model_route.is_some()
        && [from, to]
            .into_iter()
            .all(|record| record.is_active() && open(record))
}

/// Whether the team of this permission still carries new work for both.
fn group_open(row: &Stored, book: &Book, now: Timestamp) -> bool {
    book.team(&row.group).is_some_and(|team| {
        !team.archived
            && team.content.deadline > now
            && [&row.from, &row.to].into_iter().all(|party| {
                let mut members = team.content.members.iter();
                members.any(|member| member.instance == party.instance)
            })
    })
}

/// What a derived grant or its request would use of a permission.
pub(super) struct AskUse<'a> {
    pub(super) team: &'a str,
    /// None for the grant, which names no request yet.
    pub(super) request: Option<&'a str>,
    pub(super) kind: AssistantContributionKind,
    pub(super) max_tokens: NonZeroU64,
}

/// Whether a permission of the owner still carries exactly this use. The
/// caller holds the catalog lock over both records, so this takes no lock at
/// all. Every error is a refusal.
pub(super) fn stands(issuer: &Target, recipient: &Target, usage: &AskUse<'_>) -> bool {
    let scope = &issuer.record().instance.scope;
    let found = || -> Result<bool, HostError> {
        let identity = issuer.directory_identity()?;
        let root = owner_root(issuer.remote_dir(), identity, scope, false).map_err(host_error)?;
        let (directory, _) = root.ok_or(HostError::Revoked)?;
        permits(
            &read(&directory, scope)?,
            &read_book(&directory, scope)?,
            (issuer.record(), recipient.record()),
            usage,
            Timestamp::now(),
        )
    };
    found().unwrap_or(false)
}

/// As [`stands`], for stored work and the present records of its assistants.
/// This is only a first look. The worker asks again under the catalog lock.
pub(super) fn stands_for(
    owner: &Owner<'_>,
    catalog: &PersonalUiaCatalog,
    request: &ContributionRequest,
    usage: &AskUse<'_>,
    now: Timestamp,
) -> bool {
    let found = || -> Result<bool, HostError> {
        let record = |peer: &TeamPeer| catalog.read(&peer.instance.key);
        let (Some(from), Some(to)) = (record(&request.issuer)?, record(&request.recipient)?) else {
            return Ok(false);
        };
        permits(&stored(owner)?, &owner.book()?, (&from, &to), usage, now)
    };
    found().unwrap_or(false)
}

fn permits(
    requests: &Requests,
    book: &Book,
    (from, to): (&PersonalUiaRecord, &PersonalUiaRecord),
    usage: &AskUse<'_>,
    now: Timestamp,
) -> Result<bool, HostError> {
    let reserved = asking_group(usage.team).and_then(|_| book.group_of(usage.team));
    let Some(team) = reserved else {
        return Ok(false);
    };
    for row in &requests.grants {
        let carries = row.daily
            && row.current(now)
            && row.group == team.id
            && row.purpose == usage.kind
            && usage.max_tokens <= row.max_tokens
            && row.from.covers(from)
            && row.to.covers(to)
            && group_open(row, book, now);
        // The mark tells which permission a request came from.
        let named = match usage.request {
            Some(id) => id.starts_with(&prefix(&mark(&requests.owner, &row.id)?)),
            None => true,
        };
        if carries && named {
            return Ok(true);
        }
    }
    Ok(false)
}

fn statement() -> Option<ApprovedArtifact> {
    let bytes = STATEMENT.as_bytes();
    Some(ApprovedArtifact {
        digest: ContentDigest::of(bytes),
        max_bytes: NonZeroU32::new(u32::try_from(bytes.len()).ok()?)?,
    })
}

/// Whether nothing but the fixed statement is shared.
pub(super) fn is_statement(artifact: &ApprovedArtifact) -> bool {
    statement().as_ref() == Some(artifact)
}

/// The unused work grants that this permission can use now. Those of an
/// earlier epoch are void, because a peer names its epoch. One that belongs to
/// a wish carries nothing but that wish.
fn usable<'v>(
    row: &Stored,
    book: &Book,
    views: &'v [TeamLedgerView],
    issuer: &AssistantInstanceRef,
    (from, to): (&PersonalUiaRecord, &PersonalUiaRecord),
    now: Timestamp,
) -> Vec<&'v TeamGrantRow> {
    if !group_open(row, book, now) || !row.current(now) {
        return Vec::new();
    }
    views
        .iter()
        .filter(|view| book.granted_in(&view.team_id, &row.group))
        .flat_map(|view| {
            let stepless = work_group(&view.team_id).is_some();
            view.grants.iter().filter(move |found| {
                let grant = &found.grant;
                !grant.revoked
                    && !(stepless && is_statement(&grant.artifact))
                    && grant.expires_at > now
                    && grant.issuer.instance == *issuer
                    && grant.recipient.instance.coordinator == issuer.coordinator
                    && matches_record(&grant.issuer, from)
                    && matches_record(&grant.recipient, to)
                    && grant
                        .work
                        .as_ref()
                        .is_some_and(|terms| terms.kind == row.purpose)
                    && contribution_handle(grant)
                        .is_ok_and(|id| !view.contributions.iter().any(|used| used.id == id))
            })
        })
        .collect()
}

/// The sets of artifacts that a request can name now. An ask-first permission
/// never uses a grant that the owner wrote.
fn offered(
    row: &Stored,
    book: &Book,
    views: &[TeamLedgerView],
    issuer: &AssistantInstanceRef,
    pair: (&PersonalUiaRecord, &PersonalUiaRecord),
    now: Timestamp,
) -> Vec<Vec<ContentDigest>> {
    let mut sets: Vec<Vec<ContentDigest>> = Vec::new();
    let written = if row.ask_first {
        Vec::new()
    } else {
        usable(row, book, views, issuer, pair, now)
    };
    for found in written {
        let named = digests(&found.grant);
        if sets.len() < MAX_SETS && !sets.iter().any(|known| same_set(known, &named)) {
            sets.push(named);
        }
    }
    if (row.daily || row.ask_first)
        && group_open(row, book, now)
        && let Some(statement) = statement()
    {
        sets.push(vec![statement.digest]);
    }
    sets
}

fn digests(grant: &PeerReadGrant) -> Vec<ContentDigest> {
    grant.artifacts().map(|artifact| artifact.digest).collect()
}

fn same_set(approved: &[ContentDigest], named: &[ContentDigest]) -> bool {
    approved.len() == named.len() && approved.iter().all(|digest| named.contains(digest))
}

/// The request for work under exactly this grant, within all limits. The same
/// input always gives the same request.
fn change_for(
    row: &Stored,
    granted: &TeamGrantRow,
    team_deadline: Timestamp,
    request_id: String,
    brief: &str,
) -> Option<Change> {
    let grant = &granted.grant;
    let terms = grant.work.as_ref()?;
    let deadline = grant.expires_at.min(team_deadline);
    Some(Change::RequestContribution {
        request_id,
        group: row.group.clone(),
        grant: granted.id.to_string(),
        grant_revision: grant.revision,
        recipient: row.to.instance.clone(),
        kind: row.purpose,
        spec: Box::new(AssistantContributionSpec {
            brief: brief.to_owned(),
            criteria: Vec::new(),
            dependencies: Vec::new(),
            artifacts: digests(grant),
            max_tokens: row.max_tokens.min(terms.max_tokens),
            wall_secs: terms.wall_secs,
            deadline: row.expires_at.map_or(deadline, |end| end.min(deadline)),
        }),
    })
}

/// The derivation of one grant from a standing permission.
struct Derivation<'a> {
    row: &'a Stored,
    team: &'a Team,
    views: &'a [TeamLedgerView],
    from: &'a PersonalUiaRecord,
    to: &'a PersonalUiaRecord,
    issuer: &'a AssistantInstanceRef,
    plan_revision: RevisionId,
    now: Timestamp,
}

impl Derivation<'_> {
    /// The ledger for the next request of this team, and its present state if
    /// it exists already.
    fn ledger(&self) -> Result<(String, Option<&TeamLedgerView>), Refusal> {
        let group = group_digest(&self.issuer.key.scope, &self.team.id)?;
        let newest = self
            .views
            .iter()
            .filter_map(|view| {
                let (found, series) = asking_group(&view.team_id)?;
                (found == group).then_some((series, view))
            })
            .max_by_key(|(series, _)| *series);
        let series = match newest {
            Some((_, view))
                if view.grants.len().max(view.contributions.len()) < MAX_ASKS_PER_LEDGER =>
            {
                return Ok((view.team_id.clone(), Some(view)));
            }
            Some((series, _)) => series.checked_add(1).ok_or(Refusal::Unavailable)?,
            None => 0,
        };
        if self.views.len() >= MAX_LEDGERS {
            return Err(Refusal::Unavailable);
        }
        Ok((asking_team(group, series), None))
    }

    /// A grant for exactly one request, never wider than the permission.
    fn grant(&self) -> Result<PeerReadGrant, Refusal> {
        let (team_id, view) = self.ledger()?;
        let peer = |record: &PersonalUiaRecord| TeamPeer {
            instance: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: self.issuer.coordinator.clone(),
            },
            config_revision: record.config_revision,
        };
        let life = self
            .now
            .checked_add(REQUEST_LIFE)
            .map_err(|_| Refusal::Unavailable)?
            .min(self.team.content.deadline);
        Ok(PeerReadGrant {
            team_id,
            project: asking_project(
                owner_digest(&self.issuer.key.scope).map_err(|_| Refusal::Unavailable)?,
            ),
            plan_id: PlanId::new(ASKING_PLAN),
            plan_revision: self.plan_revision,
            step: TaskId::new(ASKING_STEP),
            contribution_revision: NonZeroU64::MIN,
            occurrence: free_occurrence(view).map_err(|_| Refusal::Unavailable)?,
            issuer: peer(self.from),
            recipient: peer(self.to),
            artifact: statement().ok_or(Refusal::Unavailable)?,
            revision: NonZeroU64::MIN,
            expires_at: self.row.expires_at.map_or(life, |end| end.min(life)),
            // Fixed, because a ledger never changes its limit.
            team_bytes: NonZeroU64::new(MAX_TEAM_BYTES).ok_or(Refusal::Unavailable)?,
            revoked: false,
            work: Some(WorkTerms {
                kind: self.row.purpose,
                artifacts: Vec::new(),
                max_tokens: self.row.max_tokens,
                wall_secs: REQUEST_WALL_SECS.min(self.team.content.budget.wall_secs),
            }),
        })
    }
}

/// The one request that a derived grant is for, with everything it allows.
pub(super) fn derived_request(
    grant: &PeerReadGrant,
    request_id: String,
    brief: &str,
) -> Option<ContributionRequest> {
    let terms = grant.work.as_ref()?;
    let spec = ContributionSpec {
        request_id,
        kind: terms.kind,
        return_schema: ReturnSchema::FindingsV1,
        brief: brief.to_owned(),
        criteria: Vec::new(),
        dependencies: Vec::new(),
        artifacts: terms.artifacts.clone(),
        max_tokens: terms.max_tokens,
        wall_secs: terms.wall_secs,
        deadline: grant.expires_at,
    };
    Some(ContributionRequest::for_grant(grant, Some(Box::new(spec))))
}

/// Whether the ledger accepts this request, by the public rules that it checks
/// itself. It would only do so after the grant is stored, and a grant keeps
/// its place in the ledger for good.
pub(super) fn well_formed(grant: &PeerReadGrant, request: &ContributionRequest) -> bool {
    let (Some(spec), Ok(handle)) = (request.work.as_deref(), contribution_handle(grant)) else {
        return false;
    };
    let change = Change::RequestContribution {
        request_id: spec.request_id.clone(),
        group: request.team_id.clone(),
        grant: handle.to_string(),
        grant_revision: request.grant_revision,
        recipient: request.recipient.instance.key.instance_id.clone(),
        kind: spec.kind,
        spec: Box::new(AssistantContributionSpec {
            brief: spec.brief.clone(),
            criteria: spec.criteria.clone(),
            dependencies: spec.dependencies.clone(),
            artifacts: digests(grant),
            max_tokens: spec.max_tokens,
            wall_secs: spec.wall_secs,
            deadline: spec.deadline,
        }),
    };
    change.validate().is_ok()
}

/// Store a derived grant and its fixed statement. Each step on its own,
/// because a second grant of the same number would be a conflict.
fn store_derived(
    authority: &LocalOwner<'_>,
    storage: &TeamStorage,
    grant: &PeerReadGrant,
) -> Result<(), TeamError> {
    let store = &storage.store;
    with_retry(LOCK_ATTEMPTS, || {
        store.replace_grant(authority, None, grant)
    })?;
    let reader = EvidenceDirectory::new(&storage.evidence)?;
    with_retry(LOCK_ATTEMPTS, || {
        store.with_granted_artifact_checked(
            authority,
            grant,
            &grant.artifact.digest,
            |artifact, current| reader.publish_bytes(artifact, STATEMENT.as_bytes(), current),
        )
    })
    .map(drop)
}

/// Revoke a derived grant that never got its request.
fn drop_unused(
    store: &TeamContributionStore,
    owner: &AssistantScope,
    views: &[TeamLedgerView],
    grant: &PeerReadGrant,
) {
    let found = views
        .iter()
        .filter(|view| view.team_id == grant.team_id)
        .flat_map(|view| &view.grants)
        .find(|row| row.grant == *grant);
    let Some(row) = found else {
        return;
    };
    let handle = TeamHandle {
        owner,
        team_id: &grant.team_id,
        id: row.id,
        expected: grant.revision,
    };
    if store.revoke_grant(&handle, &|| true).is_err() {
        tracing::warn!("an unused grant of a standing permission was not revoked");
    }
}

fn earlier<'v>(
    views: &'v [TeamLedgerView],
    request_id: &str,
) -> Option<(&'v TeamLedgerView, &'v TeamContributionRow)> {
    views.iter().find_map(|view| {
        let mut rows = view.contributions.iter();
        let row = rows.find(|row| asked_as(row) == Some(request_id))?;
        Some((view, row))
    })
}

fn state(row: &TeamContributionRow) -> &'static str {
    match &row.receipt.status {
        ContributionStatus::Admitted => "admitted",
        ContributionStatus::Pending if row.running => "running",
        ContributionStatus::Pending => "outcome_unknown",
        ContributionStatus::Verified { .. } => "completed",
        ContributionStatus::Failed => "failed",
        ContributionStatus::CancelledBeforeDispatch | ContributionStatus::Cancelled { .. } => {
            "cancelled"
        }
    }
}

/// One call under an ask-first permission, with everything it is checked
/// against.
struct Proposal<'a> {
    row: &'a Stored,
    from: &'a PersonalUiaRecord,
    to: &'a PersonalUiaRecord,
    book: &'a Book,
    views: &'a [TeamLedgerView],
    epoch: NonZeroU64,
    request_id: String,
    brief: &'a str,
    now: Timestamp,
}

impl Proposal<'_> {
    /// The permissions with this wish. None if the same call left the same wish
    /// open already. Work that the owner could not accept is refused at once,
    /// and nothing is granted here.
    fn stored(&self, mut requests: Requests) -> Result<Option<Requests>, Refusal> {
        let (row, now) = (self.row, self.now);
        let id = wish_id(&self.request_id)?;
        if let Some(known) = requests.wishes.iter().find(|wish| wish.id == id) {
            let open = requests.present(known, self.views, now).open();
            return if open {
                Ok(None)
            } else {
                Err(Refusal::Unavailable)
            };
        }
        requests.refresh(self.views, now);
        let team = self
            .book
            .team(&row.group)
            .filter(|_| group_open(row, self.book, now))
            .ok_or(Refusal::Unavailable)?;
        let mark = mark(&requests.owner, &row.id)?;
        if !row.ask_first
            || requests.count(row, &mark, self.views, now) >= row.max_requests.get()
            || requests.open_wishes(self.views, now) >= MAX_OPEN_WISHES
            || requests.wishes.len() >= MAX_WISHES
        {
            return Err(Refusal::Unavailable);
        }
        let life = now
            .checked_add(REQUEST_LIFE)
            .map_err(|_| Refusal::Unavailable)?
            .min(team.content.deadline);
        let wish = Wish {
            id,
            request_id: self.request_id.clone(),
            permission: row.id.clone(),
            revision: NonZeroU64::MIN,
            group: row.group.clone(),
            from: Party::of(self.from),
            to: Party::of(self.to),
            purpose: row.purpose,
            brief: Some(self.brief.to_owned()),
            max_tokens: row.max_tokens,
            wall_secs: REQUEST_WALL_SECS.min(team.content.budget.wall_secs),
            asked_at: now,
            expires_at: row.expires_at.map_or(life, |end| end.min(life)),
            state: AssistantWishState::Open,
            contribution: None,
        };
        let terms = wish.terms(self.brief);
        let pair = (self.from, self.to);
        match draft(self.book, self.views, &terms, pair, self.epoch, None, now)? {
            Draft::Open(_) => {}
            Draft::Unfit => return Err(Refusal::Invalid),
            Draft::Settled(_) | Draft::Stored(_) => return Err(Refusal::Unavailable),
        }
        requests.wishes.push(wish);
        Ok(Some(requests))
    }
}

/// What one permission allows at this moment.
pub(crate) struct Offer {
    pub(crate) tool: String,
    pub(crate) target: AssistantInstanceId,
    pub(crate) purpose: AssistantContributionKind,
    pub(crate) mode: AssistantRequestMode,
    /// A request only becomes a proposal, which the owner accepts or declines.
    pub(crate) ask_first: bool,
    /// Requests that the permission still allows, at present if it is counted
    /// per day.
    pub(crate) remaining: u32,
    /// None means until it is withdrawn.
    pub(crate) expires_at: Option<Timestamp>,
    /// The artifacts of each unused grant. For a request under the permission
    /// alone, or for a proposal, this is the fixed statement that nothing was
    /// shared.
    pub(crate) artifacts: Vec<Vec<ContentDigest>>,
}

pub(crate) struct Accepted {
    pub(crate) work: WorkId,
    pub(crate) state: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The arguments do not fit the offer.
    Invalid,
    Unavailable,
    Busy,
    /// The request may have been accepted.
    Unknown,
    /// The owner was asked first. Nothing was started.
    Proposed,
}

impl Refusal {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Invalid => {
                "The brief or the artifacts do not fit the offer. The brief needs plain text of at most 4096 bytes, and the artifacts must be exactly one of the approved sets. Nothing was started."
            }
            Self::Unavailable => "This request is not possible now. Nothing was started.",
            Self::Busy => "The teams are in use at the moment. Nothing was started.",
            Self::Unknown => "The outcome is unknown. Do not repeat this request.",
            Self::Proposed => {
                "The owner was asked to allow this request. Nothing was started. Do not repeat it. If the owner accepts it, the answer appears in a later turn."
            }
        }
    }
}

/// Only for steps before the submission, which start nothing.
impl From<HostError> for Refusal {
    fn from(error: HostError) -> Self {
        match error {
            HostError::Busy(_) => Self::Busy,
            _ => Self::Unavailable,
        }
    }
}

/// Work of another assistant for this one.
pub(crate) struct Answer {
    /// Handle of the stored receipt.
    pub(crate) receipt: ContentDigest,
    pub(crate) work: WorkId,
    /// Whether the owner asked for it, and not this assistant by itself.
    pub(crate) by_owner: bool,
    /// The assistant that did the work.
    pub(crate) target: AssistantInstanceId,
    /// Its server. None means this one.
    pub(crate) server: Option<NodeId>,
    pub(crate) purpose: AssistantContributionKind,
    pub(crate) state: &'static str,
    /// Measured use. None if unknown, which is not zero.
    pub(crate) tokens: Option<u64>,
    /// The untrusted result of completed work.
    pub(crate) result: Option<AssistantContributionResult>,
}

impl Answer {
    fn of((row, by_owner): (TeamContributionRow, bool)) -> Option<Self> {
        Some(Self {
            receipt: row.id,
            by_owner,
            state: state(&row),
            work: row.work?,
            target: row.receipt.request.recipient.instance.key.instance_id,
            server: None,
            purpose: row.receipt.request.work?.kind,
            tokens: row.tokens,
            result: row.output.map(|output| *output),
        })
    }

    /// A result from another server that the owner accepted.
    #[cfg(feature = "onion-internal-probe")]
    fn accepted(peer: AcceptedPeer) -> Self {
        Self {
            receipt: peer.receipt,
            work: peer.work,
            by_owner: true,
            target: peer.from,
            server: Some(peer.server),
            purpose: peer.kind,
            state: "completed",
            tokens: peer.tokens,
            result: Some(peer.output),
        }
    }
}

/// Only for a caller whose device has been admitted for the owner.
#[cfg(feature = "onion-internal-probe")]
fn accepted_at(
    home: &Path,
    profile: &str,
    remote: &Path,
    instance: &AssistantInstanceKey,
) -> Result<Vec<AcceptedPeer>, HostError> {
    let profile = harw_home::profile_dir(home, profile).map_err(|_| HostError::Revoked)?;
    accepted_peers(remote, &JobStore::new(&profile), instance)
}

/// Keeps the newest of both kinds, at most `MAX_ANSWERS` together.
#[cfg(feature = "onion-internal-probe")]
fn keep_newest(rows: &mut Vec<(TeamContributionRow, bool)>, peers: &mut Vec<AcceptedPeer>) {
    while rows.len() + peers.len() > MAX_ANSWERS {
        let peer_is_older = match (rows.last(), peers.last()) {
            (Some((row, _)), Some(peer)) => peer.updated_at <= row.updated_at,
            (rows, _) => rows.is_none(),
        };
        if peer_is_older {
            peers.pop();
        } else {
            rows.pop();
        }
    }
}

/// The newest work of others that one assistant coordinates: its own requests
/// under open permissions, and the results that its owner requested.
pub(crate) struct Answers {
    /// Newest first.
    pub(crate) rows: Vec<Answer>,
    pub(crate) expires_at: Timestamp,
    grants: Vec<Stored>,
    /// Receipt and revision of each result that the owner requested.
    results: Vec<(ContentDigest, NonZeroU64)>,
    /// Results from other servers exactly as the owner accepted them.
    #[cfg(feature = "onion-internal-probe")]
    peers: Vec<AssistantResultReference>,
}

/// One authenticated conversation whose assistant may ask others.
pub(crate) struct Asker {
    home: PathBuf,
    remote: PathBuf,
    profile: String,
    identity: (u64, u64),
    record: PersonalUiaRecord,
    instance: AssistantInstanceRef,
    member: VerifiedUserMembership,
    grant_revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Asker {
    pub(crate) fn new(
        home: &Path,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
    ) -> Option<Self> {
        let profile = harw_home::active_profile_name(home);
        let remote = harw_home::profile_dir(home, &profile)
            .ok()?
            .join(STATE_DIR_NAME)
            .join("remote");
        let identity = identity(&open_private(&remote).ok()?).ok()?;
        let instance = admission.instance().clone();
        (instance.key == record.instance).then(|| Self {
            home: home.to_owned(),
            remote,
            profile,
            identity,
            record: record.clone(),
            instance,
            member: admission.member().clone(),
            grant_revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        })
    }

    /// Only for showing the offers of this assistant. A request needs the
    /// admission of its conversation, which this value does not have.
    pub(crate) fn local(target: &Target) -> Option<Self> {
        let record = target.record();
        let records = RecordStore::new(&target.remote_dir().join("host"));
        Some(Self {
            home: target.home().to_owned(),
            remote: target.remote_dir().to_owned(),
            profile: target.profile_name().to_owned(),
            identity: target.directory_identity().ok()?,
            instance: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: record.coordinator_node.clone(),
                    key_fingerprint: record.coordinator_key,
                    epoch: records.durable_epoch().ok()?,
                },
            },
            record: record.clone(),
            member: target.member().clone(),
            grant_revision: NonZeroU64::MIN,
            expires_at: UNTIL_REVOKED,
        })
    }

    pub(crate) fn instance(&self) -> &AssistantInstanceId {
        &self.instance.key.instance_id
    }

    fn owner(&self) -> Owner<'_> {
        Owner::hosted(
            &self.home,
            &self.remote,
            &self.profile,
            self.identity,
            &self.instance,
        )
    }

    fn admitted(&self, now: Timestamp) -> Result<(), HostError> {
        let shared = self.remote.join("private-writer-v1").symlink_metadata();
        if now >= self.expires_at
            || harw_home::active_profile_name(&self.home) != self.profile
            || !matches!(shared, Err(error) if error.kind() == ErrorKind::NotFound)
        {
            return Err(HostError::Revoked);
        }
        require_delegate_owner(&self.remote, &self.member)
    }

    /// The asked assistant, if both are still the approved ones and accept
    /// new work.
    fn recipient(
        &self,
        owner: &Owner<'_>,
        row: &Stored,
    ) -> Result<Option<PersonalUiaRecord>, HostError> {
        let pair = [&row.from.instance, &row.to.instance];
        let Some(records) = owner.assistants(pair.into_iter())? else {
            return Ok(None);
        };
        let catalog = owner.catalog()?;
        Ok(match <[PersonalUiaRecord; 2]>::try_from(records) {
            Ok([from, to])
                if from == self.record
                    && unchanged(row, &from, &to, &|record| {
                        catalog.require_new_work(record).is_ok()
                    }) =>
            {
                Some(to)
            }
            _ => None,
        })
    }

    /// Everything that can be asked now. Reads files only, and anything that
    /// is missing or cannot be read offers nothing.
    pub(crate) fn offers(&self) -> Vec<Offer> {
        self.find_offers(Timestamp::now()).unwrap_or_default()
    }

    fn find_offers(&self, now: Timestamp) -> Result<Vec<Offer>, HostError> {
        let owner = self.owner();
        let requests = stored(&owner)?;
        let rows: Vec<&Stored> = requests
            .grants
            .iter()
            .filter(|row| row.current(now) && row.from.instance == *self.instance())
            .collect();
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        self.admitted(now)?;
        let book = owner.book()?;
        let views = owner.views(now)?;
        let mut offers = Vec::new();
        for row in rows {
            let mark = mark(owner.scope, &row.id)?;
            let used = requests.count(row, &mark, &views, now);
            let remaining = row.max_requests.get().saturating_sub(used);
            let full = row.ask_first && requests.open_wishes(&views, now) >= MAX_OPEN_WISHES;
            if remaining == 0 || full {
                continue;
            }
            let Some(to) = self.recipient(&owner, row)? else {
                continue;
            };
            let pair = (&self.record, &to);
            let artifacts = offered(row, &book, &views, &self.instance, pair, now);
            if artifacts.is_empty() {
                continue;
            }
            offers.push(Offer {
                tool: tool_name(&mark, row.purpose),
                target: row.to.instance.clone(),
                purpose: row.purpose,
                mode: row.mode,
                ask_first: row.ask_first,
                remaining,
                expires_at: row.expires_at,
                artifacts,
            });
        }
        Ok(offers)
    }

    /// The current permission behind a tool of this assistant.
    fn permission(&self, directory: &File, tool: &str) -> Result<Option<Stored>, HostError> {
        let scope = &self.instance.key.scope;
        let now = Timestamp::now();
        for row in read(directory, scope)?.grants {
            if row.current(now)
                && row.from.instance == *self.instance()
                && tool_name(&mark(scope, &row.id)?, row.purpose) == tool
            {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    /// Both assistants as the owner's local commands open them. This looks up
    /// the key of the coordinator, so it must run outside every lock.
    fn targets(&self, row: &Stored) -> Result<(Target, Target), Refusal> {
        let device = &self.member.device;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| Refusal::Unavailable)?;
        let (issuer, recipient) = runtime
            .block_on(async {
                tokio::try_join!(
                    Target::open(&self.home, device, Some(row.from.instance.as_str())),
                    Target::open(&self.home, device, Some(row.to.instance.as_str())),
                )
            })
            .map_err(|_| Refusal::Unavailable)?;
        let same = |target: &Target| {
            target.profile_name() == self.profile
                && target.remote_dir() == self.remote
                && *target.member() == self.member
                && target
                    .directory_identity()
                    .is_ok_and(|identity| identity == self.identity)
        };
        if !same(&issuer) || !same(&recipient) || *issuer.record() != self.record {
            return Err(Refusal::Unavailable);
        }
        Ok((issuer, recipient))
    }

    /// Ask another assistant once. Blocks, and must not run on a thread that
    /// drives a runtime. The caller never repeats a call by itself.
    pub(crate) fn ask(
        &self,
        source: &ItemId,
        tool: &str,
        brief: &str,
        artifacts: &[ContentDigest],
    ) -> Result<Accepted, Refusal> {
        if brief.trim().is_empty() || brief.len() > ASSISTANT_BRIEF_BYTES {
            return Err(Refusal::Invalid);
        }
        let owner = self.owner();
        let (directory, _) = owner.root(false)?.ok_or(Refusal::Unavailable)?;
        self.admitted(Timestamp::now())?;
        let row = self
            .permission(&directory, tool)?
            .ok_or(Refusal::Unavailable)?;
        let (issuer, recipient) = self.targets(&row)?;

        let held = Held::open_soon(&directory)?;
        // Decided again, because everything above ran without the lock.
        let permitted = || {
            self.permission(&directory, tool)
                .is_ok_and(|found| found.as_ref() == Some(&row))
        };
        if !permitted() {
            return Err(Refusal::Unavailable);
        }
        let now = Timestamp::now();
        let book = owner.book()?;
        let views = owner.views(now)?;
        let mark = mark(owner.scope, &row.id)?;
        let request_id = request_id(&mark, source, tool, brief, artifacts)?;
        let stored = earlier(&views, &request_id);
        if let Some((_, found)) = stored
            && let Some(work) = &found.work
        {
            return Ok(Accepted {
                work: work.clone(),
                state: state(found),
            });
        }
        let to = self
            .recipient(&owner, &row)?
            .filter(|to| to == recipient.record())
            .ok_or(Refusal::Unavailable)?;
        if row.ask_first {
            let shared = statement().ok_or(Refusal::Unavailable)?;
            if !same_set(&[shared.digest], artifacts) {
                return Err(Refusal::Invalid);
            }
            let proposal = Proposal {
                row: &row,
                from: &self.record,
                to: &to,
                book: &book,
                views: &views,
                epoch: self.instance.coordinator.epoch,
                request_id,
                brief,
                now,
            };
            if let Some(requests) = proposal.stored(read(&directory, owner.scope)?)? {
                held.save(&requests, &permitted)?;
            }
            return Err(Refusal::Proposed);
        }
        let team = book.team(&row.group).ok_or(Refusal::Unavailable)?;
        // A request under a grant that the owner wrote.
        let under = |granted: &TeamGrantRow| -> Result<ContributionRequest, Refusal> {
            let deadline = team.content.deadline;
            let change = change_for(&row, granted, deadline, request_id.clone(), brief)
                .ok_or(Refusal::Unavailable)?;
            change.validate().map_err(|_| Refusal::Invalid)?;
            match requested(&book, &views, &change, self.instance(), now) {
                Asked::Open(assignment) => {
                    let Assignment { request, .. } = *assignment;
                    Ok(request)
                }
                Asked::Stored(_) => Err(Refusal::Unknown),
                Asked::Settled(_) => Err(Refusal::Unavailable),
            }
        };
        let (request, derived) = match stored {
            // An interrupted admission goes on under its own grant.
            Some((view, found)) if asking_group(&view.team_id).is_some() => {
                if found.receipt.status != ContributionStatus::Admitted {
                    return Err(Refusal::Unavailable);
                }
                (found.receipt.request.clone(), None)
            }
            Some((view, found)) => {
                let granted = view
                    .grants
                    .iter()
                    .find(|row| contribution_handle(&row.grant).is_ok_and(|id| id == found.id))
                    .ok_or(Refusal::Unavailable)?;
                (under(granted)?, None)
            }
            None if used(&views, &mark, row.counted_since(now)) >= row.max_requests.get() => {
                return Err(Refusal::Unavailable);
            }
            None => {
                let pair = (&self.record, &to);
                let open = usable(&row, &book, &views, &self.instance, pair, now);
                let written = open
                    .iter()
                    .copied()
                    .find(|row| same_set(&digests(&row.grant), artifacts));
                if let Some(granted) = written {
                    (under(granted)?, None)
                } else if row.daily && group_open(&row, &book, now) {
                    let shared = statement().ok_or(Refusal::Unavailable)?;
                    if !same_set(&[shared.digest], artifacts) {
                        return Err(Refusal::Invalid);
                    }
                    let (_, plan_revision) =
                        asking_plan(&issuer).map_err(|_| Refusal::Unavailable)?;
                    let grant = Derivation {
                        row: &row,
                        team,
                        views: &views,
                        from: &self.record,
                        to: &to,
                        issuer: &self.instance,
                        plan_revision,
                        now,
                    }
                    .grant()?;
                    let request = derived_request(&grant, request_id.clone(), brief)
                        .ok_or(Refusal::Unavailable)?;
                    // Refused before anything is stored for it.
                    if !well_formed(&grant, &request) || !leaves_room(&request, STATEMENT) {
                        return Err(Refusal::Invalid);
                    }
                    (request, Some(grant))
                } else if open.is_empty() {
                    return Err(Refusal::Unavailable);
                } else {
                    return Err(Refusal::Invalid);
                }
            }
        };
        let spec = request.work.as_deref().ok_or(Refusal::Unavailable)?;
        let deadline = spec.deadline;

        // Work under the permission alone belongs to no project, nor does work
        // under a grant without a plan step.
        let reserved =
            asking_group(&request.team_id).is_some() || work_group(&request.team_id).is_some();
        let (root, plans) = if reserved {
            let plans = open_team_plan(&self.home, &self.profile, &request.project);
            (self.remote.clone(), plans)
        } else {
            let root = project_root(&self.home, &request.project).ok_or(Refusal::Unavailable)?;
            let plans = open_plan_at(&self.home, &self.profile, &root, &request.project);
            (root, plans)
        };
        let plans = plans.map_err(|_| Refusal::Unavailable)?;
        let limit = team_limit(&issuer, &request.team_id)?.ok_or(Refusal::Unavailable)?;
        if derived.is_some() {
            let rows = views
                .iter()
                .find(|view| view.team_id == request.team_id)
                .map(|view| view.contributions.as_slice())
                .unwrap_or_default();
            if !limit.admits(rows, spec) {
                return Err(Refusal::Unavailable);
            }
        }
        let storage = owner_storage(&self.remote, self.identity, owner.scope, derived.is_some())
            .map_err(host_error)?;
        let authority = LocalOwner {
            issuer: &issuer,
            recipient: &recipient,
            records: RecordStore::new(&self.remote.join("host")),
            plans: &plans,
            selection: TeamSelection::from(&request),
            starting: true,
            receipt_only: false,
            asking: true,
            admitted: false,
        };
        // Only called while the authority holds the catalog lock on both
        // records, so none of these checks may take it.
        let open = || {
            issuer.require_new_work().is_ok()
                && recipient.require_new_work().is_ok()
                && require_delegate_owner(&self.remote, &self.member).is_ok()
                && issuer.current_send_grant().is_ok_and(|grant| {
                    grant.revision == self.grant_revision && grant.expires_at == self.expires_at
                })
                && permitted()
                && Timestamp::now() < deadline
        };
        let submission = Submission {
            authority: &authority,
            storage: &storage,
            open: &open,
            limit: Some(limit),
        };
        let submitted = match &derived {
            Some(grant) => store_derived(&authority, &storage, grant),
            None => Ok(()),
        }
        .and_then(|()| submit_contribution(&submission, &request));
        let work = match submitted {
            Ok(work) => work,
            Err(error) => {
                tracing::warn!("a request to another assistant was not confirmed");
                let unused = derived.as_ref().map(|grant| (&storage.store, grant));
                return self.after_error(&owner, &request_id, &error, unused);
            }
        };
        drop(held);
        // The work is admitted now. A failed start is only reported.
        let place = Launch {
            home: &self.home,
            remote_dir: &self.remote,
            profile: &self.profile,
            device: &self.member.device,
            project_root: &root,
        };
        let state = match launch(&place, &storage.store, &request) {
            "started" => "started",
            _ => "admitted",
        };
        Ok(Accepted { work, state })
    }

    /// The ledger can have the request although its submission failed. It is
    /// only called a refusal if the ledger proves that it does not. Only then
    /// the grant that was derived for it is revoked. The caller still holds
    /// the lock, so no other call can have made the same request meanwhile.
    fn after_error(
        &self,
        owner: &Owner<'_>,
        request_id: &str,
        error: &TeamError,
        unused: Option<(&TeamContributionStore, &PeerReadGrant)>,
    ) -> Result<Accepted, Refusal> {
        let views = owner
            .views(Timestamp::now())
            .map_err(|_| Refusal::Unknown)?;
        match earlier(&views, request_id) {
            Some((_, row)) => row
                .work
                .clone()
                .map(|work| Accepted {
                    work,
                    state: state(row),
                })
                .ok_or(Refusal::Unknown),
            None => {
                if let Some((store, grant)) = unused {
                    drop_unused(store, owner.scope, &views, grant);
                }
                Err(match error {
                    TeamError::Storage(StoreError::Contended { .. }) => Refusal::Busy,
                    TeamError::Denied
                    | TeamError::Conflict
                    | TeamError::Budget
                    | TeamError::Evidence => Refusal::Unavailable,
                    _ => Refusal::Unknown,
                })
            }
        }
    }

    /// The newest work of others for this assistant. None if there is none. An
    /// expired or withdrawn permission ends the view of its answers, and a
    /// revoked grant the view of a result that the owner requested.
    pub(crate) fn answers(&self, now: Timestamp) -> Result<Option<Answers>, HostError> {
        let owner = self.owner();
        let own = open_permissions(&owner, self.instance(), now)?;
        let mut rows = received(owner.views(now)?, &own, &self.instance.key);
        // The owner's own requests are reported once they are done.
        rows.retain(|(row, by_owner)| !by_owner || finished(row));
        rows.truncate(MAX_ANSWERS);
        // They never hide the answers of this server.
        #[cfg(feature = "onion-internal-probe")]
        let mut peers = if self.admitted(now).is_ok() {
            accepted_at(&self.home, &self.profile, &self.remote, &self.instance.key)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        #[cfg(feature = "onion-internal-probe")]
        keep_newest(&mut rows, &mut peers);
        let empty = rows.is_empty();
        #[cfg(feature = "onion-internal-probe")]
        let empty = empty && peers.is_empty();
        if empty {
            return Ok(None);
        }
        self.admitted(now)?;
        let grants: Vec<Stored> = own
            .into_iter()
            .filter(|(prefix, _)| {
                rows.iter()
                    .any(|(row, _)| asked_as(row).is_some_and(|id| id.starts_with(prefix)))
            })
            .map(|(_, grant)| grant)
            .collect();
        let results = rows
            .iter()
            .filter(|(_, by_owner)| *by_owner)
            .map(|(row, _)| (row.id, row.revision))
            .collect();
        #[cfg(feature = "onion-internal-probe")]
        let references = peers.iter().map(|peer| peer.reference.clone()).collect();
        let shown = dated(rows);
        #[cfg(feature = "onion-internal-probe")]
        let shown = shown.chain(
            peers
                .into_iter()
                .map(|peer| (peer.updated_at, Answer::accepted(peer))),
        );
        Ok(Some(Answers {
            expires_at: grants
                .iter()
                .filter_map(|grant| grant.expires_at)
                .fold(self.expires_at, Ord::min),
            results,
            rows: newest_first(shown),
            grants,
            #[cfg(feature = "onion-internal-probe")]
            peers: references,
        }))
    }

    /// Whether these answers may still be shown to this assistant. Reads files
    /// only.
    pub(crate) fn still_allows(&self, answers: &Answers) -> bool {
        let now = Timestamp::now();
        let owner = self.owner();
        let allowed = now < answers.expires_at
            && self.admitted(now).is_ok()
            && stored(&owner).is_ok_and(|requests| unwithdrawn(&requests, &answers.grants))
            && (answers.results.is_empty()
                || owner.views(now).is_ok_and(|views| {
                    still_approved(views, &answers.results, &self.instance.key)
                }));
        // A later decision, a revoked grant or a damaged text ends the view.
        #[cfg(feature = "onion-internal-probe")]
        let allowed = allowed
            && (answers.peers.is_empty()
                || accepted_at(&self.home, &self.profile, &self.remote, &self.instance.key)
                    .is_ok_and(|rows| {
                        answers
                            .peers
                            .iter()
                            .all(|peer| rows.iter().any(|row| row.reference == *peer))
                    }));
        allowed
    }
}

fn dated(
    rows: Vec<(TeamContributionRow, bool)>,
) -> impl Iterator<Item = (Option<Timestamp>, Answer)> {
    rows.into_iter()
        .filter_map(|row| Some((row.0.updated_at, Answer::of(row)?)))
}

/// An unknown time sorts last.
fn newest_first(rows: impl Iterator<Item = (Option<Timestamp>, Answer)>) -> Vec<Answer> {
    let mut rows: Vec<_> = rows.collect();
    rows.sort_by_key(|(updated_at, _)| Reverse(*updated_at));
    rows.into_iter().map(|(_, answer)| answer).collect()
}

/// All work of others for this assistant, in every state and newest first. The
/// caller shows it to the device of this membership only.
pub(crate) fn contributed(
    source: &Source,
    member: &VerifiedUserMembership,
    now: Timestamp,
) -> Result<Vec<Answer>, HostError> {
    require_delegate_owner(&source.remote, member)?;
    let owner = mounted(source);
    let instance = &source.instance.key;
    let own = open_permissions(&owner, &instance.instance_id, now)?;
    let rows = dated(received(owner.views(now)?, &own, instance));
    #[cfg(feature = "onion-internal-probe")]
    let rows = rows.chain(
        accepted_at(&source.home, &source.profile, &source.remote, instance)?
            .into_iter()
            .map(|peer| (peer.updated_at, Answer::accepted(peer))),
    );
    Ok(newest_first(rows))
}

/// The current permissions of this assistant to ask others, each with the
/// beginning of its request IDs.
fn open_permissions(
    owner: &Owner<'_>,
    instance: &AssistantInstanceId,
    now: Timestamp,
) -> Result<Vec<(String, Stored)>, HostError> {
    stored(owner)?
        .grants
        .into_iter()
        .filter(|row| row.current(now) && row.from.instance == *instance)
        .map(|row| Ok((prefix(&mark(owner.scope, &row.id)?), row)))
        .collect()
}

/// Whether these permissions are still stored exactly as they were read.
fn unwithdrawn(requests: &Requests, grants: &[Stored]) -> bool {
    grants.iter().all(|grant| requests.grants.contains(grant))
}

/// Whether every one of these results is still there and approved.
fn still_approved(
    views: Vec<TeamLedgerView>,
    results: &[(ContentDigest, NonZeroU64)],
    instance: &AssistantInstanceKey,
) -> bool {
    let rows = received(views, &[], instance);
    results.iter().all(|(id, revision)| {
        rows.iter()
            .any(|(row, _)| row.id == *id && row.revision == *revision)
    })
}

fn finished(row: &TeamContributionRow) -> bool {
    matches!(
        row.receipt.status,
        ContributionStatus::Verified { .. } | ContributionStatus::Failed
    )
}

/// The analysis and review work that this assistant issued, newest first and
/// with whether its owner requested it. Its own requests need one of these
/// permissions. The review of an incident, a revoked grant and the work of
/// other members of a team are never part of it.
fn received(
    views: Vec<TeamLedgerView>,
    own: &[(String, Stored)],
    instance: &AssistantInstanceKey,
) -> Vec<(TeamContributionRow, bool)> {
    let mut rows: Vec<(TeamContributionRow, bool)> = views
        .into_iter()
        .filter(|view| view.team_id != INCIDENT_TEAM)
        .flat_map(|view| view.contributions)
        .filter(|row| {
            row.work.is_some()
                && row.receipt.request.issuer.instance.key == *instance
                && !matches!(
                    row.approval,
                    ContributionApproval::Revoked | ContributionApproval::Missing
                )
        })
        .filter_map(|row| {
            let id = asked_as(&row)?;
            let by_owner = !id.starts_with(REQUEST_PREFIX);
            (by_owner || own.iter().any(|(prefix, _)| id.starts_with(prefix)))
                .then_some((row, by_owner))
        })
        .collect();
    // An unknown time sorts last.
    rows.sort_by(|(a, _), (b, _)| b.updated_at.cmp(&a.updated_at));
    rows
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use clap::Parser as _;
    use harw_plan_bridge::team_plan::PROPOSAL_PREFIX;
    use harw_session_host::uia_catalog::PersonalUiaModelRoute;
    use harw_types::{ModelId, ProviderId, SessionId};

    use super::*;
    use crate::personal_uia_team::contribution::all_leave_room;
    use crate::personal_uia_team::groups::{
        self,
        tests::{
            TestResult, archive, ask, at, book, funded_book, grant_row, new_grant, requested_row,
            review_grant, revision, scope, settled, view,
        },
    };

    const BRIEF: &str = "Compare both routes";

    fn instance(name: &str) -> TestResult<AssistantInstanceId> {
        Ok(AssistantInstanceId::parse(name)?)
    }

    /// The record behind one side of `review_grant`.
    pub(in crate::personal_uia_team) fn record(name: &str) -> TestResult<PersonalUiaRecord> {
        let mut peer = review_grant(1, 500)?.issuer.instance;
        peer.key.instance_id = instance(name)?;
        Ok(PersonalUiaRecord {
            instance: peer.key,
            coordinator_node: peer.coordinator.node,
            coordinator_key: peer.coordinator.key_fingerprint,
            canonical_session: SessionId::try_from_str("fixture-session")?,
            definition: DefinitionRef {
                id: "fixture".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"definition"),
            },
            config_revision: NonZeroU64::MIN,
            model_route: Some(PersonalUiaModelRoute {
                provider: ProviderId::try_from_str("fixture-provider")?,
                model: ModelId::try_from_str("fixture-model")?,
            }),
            profile_policy: None,
            created_at: None,
            lifecycle: Default::default(),
        })
    }

    fn parties() -> TestResult<(Party, Party)> {
        Ok((Party::of(&record("one")?), Party::of(&record("two")?)))
    }

    fn allow(id: &str, max_requests: u32) -> TestResult<Change> {
        let change = Change::AllowRequests {
            id: id.into(),
            group: "travel".into(),
            to: instance("two")?,
            purpose: AssistantContributionKind::Review,
            mode: if max_requests == 1 {
                AssistantRequestMode::OneTask
            } else {
                AssistantRequestMode::Standing
            },
            max_requests: NonZeroU32::new(max_requests).ok_or("requests")?,
            max_tokens: revision(300)?,
            expires_at: None,
            daily: false,
            ask_first: false,
        };
        change.validate()?;
        Ok(change)
    }

    /// The same as a standing permission that needs no further grant.
    fn allow_daily(id: &str, max_requests: u32) -> TestResult<Change> {
        let mut change = allow(id, max_requests)?;
        if let Change::AllowRequests { daily, .. } = &mut change {
            *daily = true;
        }
        change.validate()?;
        Ok(change)
    }

    /// The same, but each request waits for the owner. Its limit leaves room
    /// for an answer.
    fn allow_first(id: &str, max_requests: u32) -> TestResult<Change> {
        let mut change = allow(id, max_requests)?;
        if let Change::AllowRequests {
            ask_first,
            max_tokens,
            ..
        } = &mut change
        {
            *ask_first = true;
            *max_tokens = revision(20_000)?;
        }
        change.validate()?;
        Ok(change)
    }

    /// What this brief under the permission `reviews` leaves behind.
    fn propose(
        requests: &Requests,
        views: &[TeamLedgerView],
        brief: &str,
        now: i64,
    ) -> TestResult<Result<Option<Requests>, Refusal>> {
        let row = &requests.grants[0];
        let call = ContentDigest::of(brief.as_bytes()).to_string();
        let proposal = Proposal {
            row,
            from: &record("one")?,
            to: &record("two")?,
            book: &funded_book()?,
            views,
            epoch: NonZeroU64::MIN,
            request_id: format!("{}{}", prefix(&mark(&scope()?, &row.id)?), &call[..40]),
            brief,
            now: at(now)?,
        };
        Ok(proposal.stored(requests.clone()))
    }

    /// One open wish of second 10 under `reviews`.
    fn wished() -> TestResult<Requests> {
        let requests = with(&[allow_first("reviews", 2)?])?;
        let stored = propose(&requests, &[], BRIEF, 10)?.map_err(Refusal::text)?;
        Ok(stored.ok_or("wish")?)
    }

    /// The ledger after the grant of the only wish was written, and with the
    /// request if `status` is given.
    fn wish_ledger(
        requests: &Requests,
        status: Option<ContributionStatus>,
    ) -> TestResult<TeamLedgerView> {
        let wish = &requests.wishes[0];
        let pair = (&record("one")?, &record("two")?);
        let book = funded_book()?;
        let terms = wish.terms(BRIEF);
        let draft = draft(&book, &[], &terms, pair, NonZeroU64::MIN, None, at(10)?)?;
        let grant = new_grant(draft)?;
        let mut rows = Vec::new();
        if let Some(status) = status {
            let written = review_grant(1, 500)?;
            let mut row = requested_row(&written, &ask(&written, json!({}))?, status)?;
            row.receipt.request =
                derived_request(&grant, wish.request_id.clone(), BRIEF).ok_or("request")?;
            row.id = contribution_handle(&grant)?;
            rows.push(row);
        }
        let team = grant.team_id.clone();
        Ok(view(&team, vec![grant_row(grant)?], rows))
    }

    fn answer(requests: &Requests, accept: bool, expected: u64) -> Change {
        let id = requests.wishes[0].id.to_string();
        if accept {
            Change::AcceptWish { id, expected }
        } else {
            Change::DeclineWish { id, expected }
        }
    }

    fn settled_wish(
        requests: &Requests,
        views: &[TeamLedgerView],
        change: &Change,
        now: i64,
    ) -> TestResult<Decision> {
        let book = funded_book()?;
        let (decision, _) =
            settle_wish(requests, &book, views, &instance("one")?, change, at(now)?);
        Ok(decision)
    }

    fn withdraw(id: &str, expected: u64) -> Change {
        Change::WithdrawRequests {
            id: id.into(),
            expected,
        }
    }

    fn with(changes: &[Change]) -> TestResult<Requests> {
        let mut requests = Requests::empty(&scope()?);
        for change in changes {
            assert_eq!(asked(&requests, change)?, Decision::Ready);
            advance(&mut requests, change, Some(parties()?))?;
        }
        Ok(requests)
    }

    fn asked(requests: &Requests, change: &Change) -> TestResult<Decision> {
        Ok(settle(
            requests,
            &book()?,
            &instance("one")?,
            change,
            Some(&parties()?),
            at(10)?,
        ))
    }

    fn row(max_requests: u32) -> TestResult<Stored> {
        let mut requests = with(&[allow("reviews", max_requests)?])?;
        Ok(requests.grants.remove(0))
    }

    fn daily_row(max_requests: u32) -> TestResult<Stored> {
        let mut requests = with(&[allow_daily("reviews", max_requests)?])?;
        Ok(requests.grants.remove(0))
    }

    /// The grant that second 10 derives from `row` beside these ledgers.
    fn derive(row: &Stored, views: &[TeamLedgerView]) -> TestResult<PeerReadGrant> {
        let (from, to) = (record("one")?, record("two")?);
        let book = book()?;
        let issuer = review_grant(1, 500)?.issuer.instance;
        let derivation = Derivation {
            row,
            team: book.team("travel").ok_or("team")?,
            views,
            from: &from,
            to: &to,
            issuer: &issuer,
            plan_revision: RevisionId::new(2),
            now: at(10)?,
        };
        Ok(derivation.grant().map_err(Refusal::text)?)
    }

    /// The stored request under a derived grant.
    fn derived_row(
        row: &Stored,
        grant: &PeerReadGrant,
        status: ContributionStatus,
    ) -> TestResult<TeamContributionRow> {
        let written = review_grant(1, 500)?;
        let mut found = requested_row(&written, &ask(&written, json!({}))?, status)?;
        let id = format!("{}x", prefix(&mark(&scope()?, &row.id)?));
        found.receipt.request = derived_request(grant, id, BRIEF).ok_or("request")?;
        found.id = contribution_handle(grant)?;
        Ok(found)
    }

    /// The handles of the grants that `row` can use at second 10.
    fn open(row: &Stored, book: &Book, views: &[TeamLedgerView]) -> TestResult<usize> {
        let issuer = review_grant(1, 500)?.issuer.instance;
        let pair = (&record("one")?, &record("two")?);
        Ok(usable(row, book, views, &issuer, pair, at(10)?).len())
    }

    fn change(
        row: &Stored,
        grant: &PeerReadGrant,
        source: &ItemId,
        brief: &str,
    ) -> TestResult<Change> {
        let mark = mark(&scope()?, &row.id)?;
        let tool = tool_name(&mark, row.purpose);
        let id = request_id(&mark, source, &tool, brief, &digests(grant))?;
        let change =
            change_for(row, &grant_row(grant.clone())?, at(5000)?, id, brief).ok_or("change")?;
        change.validate()?;
        Ok(change)
    }

    fn private_directory() -> TestResult<(tempfile::TempDir, File)> {
        let temp = tempfile::tempdir()?;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
        let directory = open_private(temp.path())?;
        Ok((temp, directory))
    }

    #[test]
    fn one_permission_is_open_for_the_same_pair_and_purpose() -> TestResult {
        let first = allow("reviews", 3)?;
        let mut requests = with(std::slice::from_ref(&first))?;
        assert_eq!(asked(&requests, &first)?, Decision::Done);
        assert_eq!(
            asked(&requests, &allow("reviews", 4)?)?,
            Decision::Conflict(Some(1))
        );
        assert_eq!(asked(&requests, &allow("more", 3)?)?, Decision::Protected);
        assert_eq!(
            asked(&requests, &withdraw("other", 1))?,
            Decision::Conflict(None)
        );
        assert_eq!(
            asked(&requests, &withdraw("reviews", 2))?,
            Decision::Conflict(Some(1))
        );

        advance(&mut requests, &withdraw("reviews", 1), None)?;
        assert_eq!(asked(&requests, &withdraw("reviews", 1))?, Decision::Done);
        assert_eq!(
            asked(&requests, &withdraw("reviews", 2))?,
            Decision::Protected
        );
        // The name stays used, and another one is free again.
        assert_eq!(asked(&requests, &first)?, Decision::Conflict(Some(2)));
        assert_eq!(asked(&requests, &allow("more", 3)?)?, Decision::Ready);
        Ok(())
    }

    #[test]
    fn a_permission_needs_a_team_two_current_members_and_time() -> TestResult {
        let requests = Requests::empty(&scope()?);
        let one = instance("one")?;
        let change = allow("reviews", 3)?;
        let pair = parties()?;
        let decide = |book: &Book, from: &AssistantInstanceId, parties, now| {
            settle(&requests, book, from, &change, parties, now)
        };
        assert_eq!(
            decide(&book()?, &one, Some(&pair), at(10)?),
            Decision::Ready
        );
        for refused in [
            decide(&book()?, &one, None, at(10)?),
            decide(&book()?, &one, Some(&pair), at(5000)?),
            decide(&book()?, &instance("two")?, Some(&pair), at(10)?),
            decide(&book()?, &instance("three")?, Some(&pair), at(10)?),
            decide(&Book::empty(&scope()?), &one, Some(&pair), at(10)?),
        ] {
            assert_eq!(refused, Decision::Protected);
        }
        let mut archived = book()?;
        groups::advance(&mut archived, &archive(1))?;
        assert_eq!(
            decide(&archived, &one, Some(&pair), at(10)?),
            Decision::Protected
        );
        let mut ended = allow("reviews", 3)?;
        if let Change::AllowRequests { expires_at, .. } = &mut ended {
            *expires_at = Some(at(10)?);
        }
        assert_eq!(asked(&requests, &ended)?, Decision::Protected);
        // Another assistant cannot withdraw it.
        let requests = with(&[change])?;
        let foreign = settle(
            &requests,
            &book()?,
            &instance("two")?,
            &withdraw("reviews", 1),
            None,
            at(10)?,
        );
        assert_eq!(foreign, Decision::Conflict(None));
        Ok(())
    }

    #[test]
    fn requests_are_counted_by_the_mark_of_their_permission() -> TestResult {
        let row = row(2)?;
        let other = Stored {
            id: "other".into(),
            ..row.clone()
        };
        let (first, second) = (review_grant(1, 500)?, review_grant(2, 500)?);
        let source = ItemId::new();
        let asked = change(&row, &first, &source, BRIEF)?;
        let elsewhere = change(&other, &second, &source, BRIEF)?;
        let views = [view(
            "travel",
            vec![],
            vec![
                requested_row(&first, &asked, ContributionStatus::Failed)?,
                requested_row(&second, &elsewhere, ContributionStatus::Admitted)?,
            ],
        )];
        let owner = scope()?;
        let mark_of = |row: &Stored| mark(&owner, &row.id);
        // Failed work counts as well, because nothing is ever repeated.
        assert_eq!(used(&views, &mark_of(&row)?, None), 1);
        assert_eq!(used(&views, &mark_of(&other)?, None), 1);
        assert_eq!(used(&[], &mark_of(&row)?, None), 0);
        assert_eq!(row.listed(None).used, None);
        Ok(())
    }

    #[test]
    fn a_daily_permission_counts_one_day_and_every_unknown_time() -> TestResult {
        let (lifetime, daily) = (row(9)?, daily_row(9)?);
        let mut rows = Vec::new();
        for (occurrence, updated_at) in [(1, Some(100)), (2, Some(90_000)), (3, None)] {
            let grant = review_grant(occurrence, 500)?;
            let asked = change(&daily, &grant, &ItemId::new(), BRIEF)?;
            let mut found = requested_row(&grant, &asked, ContributionStatus::Failed)?;
            found.updated_at = updated_at.map(at).transpose()?;
            rows.push(found);
        }
        let views = [view("travel", vec![], rows)];
        let mark = mark(&scope()?, &daily.id)?;
        let count = |row: &Stored, now| -> TestResult<u32> {
            Ok(used(&views, &mark, row.counted_since(at(now)?)))
        };
        assert_eq!(count(&daily, 90_000)?, 2);
        assert_eq!(count(&daily, 80_000)?, 3);
        // The time of the third one is unknown, so it always counts.
        assert_eq!(count(&daily, 9_000_000)?, 1);
        assert_eq!(count(&lifetime, 9_000_000)?, 3);
        Ok(())
    }

    #[test]
    fn an_older_permission_loads_and_keeps_its_meaning() -> TestResult {
        let owner = scope()?;
        let mut stored = json!(with(&[allow("reviews", 3)?])?);
        for side in ["from", "to"] {
            let party = stored["grants"][0][side].as_object_mut().ok_or("party")?;
            assert!(party.remove("binding").is_some());
        }
        let grant = stored["grants"][0].as_object().ok_or("grant")?;
        assert!(!grant.contains_key("daily") && !grant.contains_key("ask_first"));
        assert!(stored.get("wishes").is_none());
        let requests: Requests = serde_json::from_value(stored.clone())?;
        assert!(requests.valid_for(&owner));
        assert_eq!(json!(requests), stored);

        let row = &requests.grants[0];
        assert!(!row.daily && row.counted_since(at(10)?).is_none());
        // Each request still needs a grant that the owner wrote.
        let derived = derive(&daily_row(3)?, &[])?;
        let usage = AskUse {
            team: &derived.team_id,
            request: None,
            kind: AssistantContributionKind::Review,
            max_tokens: NonZeroU64::MIN,
        };
        let (from, to) = (record("one")?, record("two")?);
        assert!(!permits(
            &requests,
            &book()?,
            (&from, &to),
            &usage,
            at(10)?
        )?);
        // It holds for exactly one revision, and a repeated change finds it.
        let mut resumed = from.clone();
        resumed.config_revision = revision(3)?;
        assert!(row.from.covers(&from) && !row.from.covers(&resumed));
        assert_eq!(asked(&requests, &allow("reviews", 3)?)?, Decision::Done);
        assert_eq!(
            asked(&requests, &allow_daily("reviews", 3)?)?,
            Decision::Conflict(Some(1))
        );
        Ok(())
    }

    #[test]
    fn a_pause_keeps_the_permission_and_another_assistant_ends_it() -> TestResult {
        let mut first = record("one")?;
        first.config_revision = revision(5)?;
        let party = Party::of(&first);
        let mut resumed = first.clone();
        resumed.config_revision = revision(7)?;
        assert!(party.covers(&first) && party.covers(&resumed));

        let mut earlier = first.clone();
        earlier.config_revision = revision(4)?;
        let mut model = resumed.clone();
        if let Some(route) = &mut model.model_route {
            route.model = ModelId::try_from_str("another-model")?;
        }
        let mut session = resumed.clone();
        session.canonical_session = SessionId::new();
        let mut persona = resumed.clone();
        persona.definition.revision = revision(2)?;
        let mut host = resumed.clone();
        host.lifecycle.host = Some(ContentDigest::of(b"host"));
        let mut restored = resumed.clone();
        restored.lifecycle.minimum_epoch = Some(revision(2)?);
        let mut coordinator = resumed.clone();
        coordinator.coordinator_key = [9; 32];
        let mut other = resumed;
        other.instance.instance_id = instance("two")?;
        for changed in [
            earlier,
            model,
            session,
            persona,
            host,
            restored,
            coordinator,
            other,
        ] {
            assert!(!party.covers(&changed));
        }
        Ok(())
    }

    #[test]
    fn a_derived_use_needs_its_exact_permission_as_it_is_now() -> TestResult {
        let requests = with(&[allow_daily("reviews", 3)?])?;
        let row = &requests.grants[0];
        let grant = derive(row, &[])?;
        let id = format!("{}x", prefix(&mark(&scope()?, &row.id)?));
        let pair = (record("one")?, record("two")?);
        let usage = || AskUse {
            team: &grant.team_id,
            request: Some(&id),
            kind: AssistantContributionKind::Review,
            max_tokens: row.max_tokens,
        };
        let check = |requests: &Requests, book: &Book, usage: &AskUse<'_>, now: i64| {
            let pair = (&pair.0, &pair.1);
            TestResult::Ok(permits(requests, book, pair, usage, at(now)?)?)
        };
        assert!(check(&requests, &book()?, &usage(), 10)?);
        let granting = AskUse {
            request: None,
            ..usage()
        };
        assert!(check(&requests, &book()?, &granting, 10)?);

        let foreign_group = asking_team(ContentDigest::of(b"group"), 0);
        for refused in [
            AskUse {
                team: "travel",
                ..usage()
            },
            AskUse {
                team: &foreign_group,
                ..usage()
            },
            AskUse {
                request: Some("peer-0123456789abcdef-x"),
                ..usage()
            },
            AskUse {
                kind: AssistantContributionKind::Analysis,
                ..usage()
            },
            AskUse {
                max_tokens: revision(301)?,
                ..usage()
            },
        ] {
            assert!(!check(&requests, &book()?, &refused, 10)?);
        }

        let edited = |edit: fn(&mut Stored)| {
            let mut requests = requests.clone();
            edit(&mut requests.grants[0]);
            requests
        };
        for ended in [
            edited(|row| row.revoked = true),
            edited(|row| row.expires_at = Some(Timestamp::UNIX_EPOCH)),
            edited(|row| row.daily = false),
            edited(|row| row.purpose = AssistantContributionKind::Analysis),
            edited(|row| row.group = "attic".into()),
            Requests::empty(&scope()?),
        ] {
            assert!(!check(&ended, &book()?, &usage(), 10)?);
        }

        let mut archived = book()?;
        groups::advance(&mut archived, &archive(1))?;
        let mut without = book()?;
        let members = &mut without.groups[0].content.members;
        members.retain(|member| member.instance.as_str() != "two");
        for closed in [archived, without, Book::empty(&scope()?)] {
            assert!(!check(&requests, &closed, &usage(), 10)?);
        }
        assert!(!check(&requests, &book()?, &usage(), 5000)?);
        Ok(())
    }

    #[test]
    fn a_derived_grant_is_for_one_use_and_never_wider_than_its_permission() -> TestResult {
        let mut row = daily_row(3)?;
        let first = derive(&row, &[])?;
        let group = group_digest(&scope()?, "travel")?;
        assert_eq!(first.team_id, asking_team(group, 0));
        assert_eq!(first.occurrence, NonZeroU64::MIN);
        assert!(is_statement(&first.artifact));
        // The end of the team comes before the seven days.
        assert_eq!(first.expires_at, at(5000)?);
        let terms = first.work.as_ref().ok_or("terms")?;
        assert!(terms.artifacts.is_empty() && terms.kind == row.purpose);
        assert_eq!((terms.max_tokens.get(), terms.wall_secs.get()), (300, 600));

        let request = derived_request(&first, "peer-x".into(), BRIEF).ok_or("request")?;
        let spec = request.work.as_deref().ok_or("spec")?;
        assert_eq!(spec.max_tokens, terms.max_tokens);
        assert_eq!(spec.deadline, first.expires_at);
        assert!(spec.dependencies.is_empty() && spec.artifacts.is_empty());

        row.expires_at = Some(at(400)?);
        assert_eq!(derive(&row, &[])?.expires_at, at(400)?);
        // The next request never shares the number of the first one.
        let ledger = view(&first.team_id, vec![grant_row(first.clone())?], vec![]);
        let second = derive(&row, std::slice::from_ref(&ledger))?;
        assert_eq!(second.team_id, first.team_id);
        assert_eq!(second.occurrence.get(), 2);

        // A full ledger is followed by the next one, while there is room.
        let mut full = ledger;
        full.grants = vec![grant_row(first)?; MAX_ASKS_PER_LEDGER];
        let next = derive(&row, std::slice::from_ref(&full))?;
        assert_eq!(next.team_id, asking_team(group, 1));
        let mut many = vec![full];
        many.resize_with(MAX_LEDGERS, || view("travel", vec![], vec![]));
        assert!(derive(&row, &many).is_err());
        Ok(())
    }

    #[test]
    fn an_ask_first_permission_offers_nothing_but_the_statement() -> TestResult {
        let requests = with(&[allow_first("reviews", 2)?])?;
        let row = &requests.grants[0];
        assert!(row.ask_first && !row.daily);
        let issuer = review_grant(1, 500)?.issuer.instance;
        let pair = (&record("one")?, &record("two")?);
        let written = [view(
            "travel",
            vec![grant_row(review_grant(1, 500)?)?],
            vec![],
        )];
        let sets = |row: &Stored, book: &Book| -> TestResult<usize> {
            Ok(offered(row, book, &written, &issuer, pair, at(10)?).len())
        };
        let shared = statement().ok_or("statement")?;
        assert_eq!(
            offered(row, &book()?, &written, &issuer, pair, at(10)?),
            [vec![shared.digest]]
        );
        // A daily one also offers the grant that the owner wrote.
        assert_eq!(sets(&daily_row(3)?, &book()?)?, 2);
        let mut archived = book()?;
        groups::advance(&mut archived, &archive(1))?;
        assert_eq!(sets(row, &archived)?, 0);

        // It carries no work by itself.
        let derived = derive(&daily_row(3)?, &[])?;
        let usage = AskUse {
            team: &derived.team_id,
            request: None,
            kind: AssistantContributionKind::Review,
            max_tokens: NonZeroU64::MIN,
        };
        assert!(!permits(&requests, &book()?, pair, &usage, at(10)?)?);
        Ok(())
    }

    #[test]
    fn one_call_leaves_one_wish_and_nothing_else() -> TestResult {
        let requests = wished()?;
        assert!(requests.valid_for(&scope()?));
        let read: Requests = serde_json::from_value(json!(requests))?;
        assert!(read.valid_for(&scope()?) && read.wishes == requests.wishes);
        let [wish] = requests.wishes.as_slice() else {
            return Err("one wish".into());
        };
        assert_eq!(wish.brief(), Some(BRIEF));
        assert_eq!((wish.max_tokens.get(), wish.wall_secs.get()), (20_000, 900));
        assert_eq!(wish.expires_at, at(10)?.checked_add(REQUEST_LIFE)?);
        // The same call finds it again.
        assert!(matches!(propose(&requests, &[], BRIEF, 11)?, Ok(None)));

        for unfit in ["Compare\0both routes", " "] {
            let refused = propose(&requests, &[], unfit, 11)?;
            assert!(matches!(refused, Err(Refusal::Invalid)));
        }
        // Two proposals are allowed in 24 hours, whatever became of them.
        let two = propose(&requests, &[], "Other", 20)?.map_err(Refusal::text)?;
        let mut two = two.ok_or("second wish")?;
        two.wishes[0] = two.wishes[0].closed(AssistantWishState::Declined, None);
        let third = |now| propose(&two, &[], "Third", now);
        assert!(matches!(third(30)?, Err(Refusal::Unavailable)));
        assert!(matches!(third(90_000)?, Ok(Some(_))));
        // A call that the owner declined is not proposed again.
        let again = propose(&two, &[], BRIEF, 90_000)?;
        assert!(matches!(again, Err(Refusal::Unavailable)));

        // A permission without this mode leaves no wish.
        let daily = with(&[allow_daily("reviews", 3)?])?;
        assert!(propose(&daily, &[], BRIEF, 10)?.is_err());
        let mut foreign = json!(requests);
        foreign["grants"][0]["ask_first"] = json!(false);
        let foreign: Requests = serde_json::from_value(foreign)?;
        assert!(!foreign.valid_for(&scope()?));
        Ok(())
    }

    #[test]
    fn a_wish_ends_with_its_time_its_permission_or_its_refusal() -> TestResult {
        let requests = wished()?;
        let shown = |requests: &Requests, now| -> TestResult<AssistantWorkWish> {
            let mut rows = wishes(requests, &[], at(now)?);
            Ok(rows.pop().ok_or("wish")?)
        };
        let open = shown(&requests, 11)?;
        assert!(open.state == AssistantWishState::Open && open.brief.is_some());
        let (accept, decline) = (answer(&requests, true, 1), answer(&requests, false, 1));
        for change in [&accept, &decline] {
            assert_eq!(settled_wish(&requests, &[], change, 11)?, Decision::Ready);
        }
        assert_eq!(
            settled_wish(&requests, &[], &answer(&requests, true, 2), 11)?,
            Decision::Conflict(Some(1))
        );
        let late = 10 + 7 * 24 * 60 * 60;
        let old = shown(&requests, late)?;
        assert!(old.state == AssistantWishState::Ended && old.brief.is_none());

        let mut withdrawn = requests.clone();
        advance(&mut withdrawn, &withdraw("reviews", 1), None)?;
        assert!(withdrawn.valid_for(&scope()?));
        assert!(shown(&withdrawn, 11)?.state == AssistantWishState::Ended);
        let mut declined = requests.clone();
        declined.wishes[0] = requests.wishes[0].closed(AssistantWishState::Declined, None);
        assert!(declined.valid_for(&scope()?));
        for (closed, now) in [(&requests, late), (&withdrawn, 11), (&declined, 11)] {
            assert_eq!(
                settled_wish(closed, &[], &accept, now)?,
                Decision::Conflict(Some(2))
            );
        }
        assert_eq!(settled_wish(&declined, &[], &decline, 11)?, Decision::Done);

        // Only the assistant that asked can bring the answer.
        let (foreign, _) = settle_wish(
            &requests,
            &funded_book()?,
            &[],
            &instance("two")?,
            &accept,
            at(11)?,
        );
        assert_eq!(foreign, Decision::Conflict(None));
        // A closed wish is forgotten once it is too old to count.
        declined.refresh(&[], at(late)?);
        assert!(declined.wishes.is_empty());
        Ok(())
    }

    #[test]
    fn an_accepted_wish_is_one_contribution() -> TestResult {
        let requests = wished()?;
        let (accept, decline) = (answer(&requests, true, 1), answer(&requests, false, 1));
        // Only its grant is there, so both answers are still possible.
        let granted = [wish_ledger(&requests, None)?];
        for change in [&accept, &decline] {
            assert_eq!(
                settled_wish(&requests, &granted, change, 11)?,
                Decision::Ready
            );
        }
        // An interrupted submission can only go on.
        let mut begun = [wish_ledger(&requests, Some(ContributionStatus::Admitted))?];
        begun[0].contributions[0].work = None;
        assert_eq!(
            settled_wish(&requests, &begun, &accept, 11)?,
            Decision::Ready
        );
        assert_eq!(
            settled_wish(&requests, &begun, &decline, 11)?,
            Decision::Conflict(Some(1))
        );

        // The ledger decides, also if the acceptance was not noted here.
        let done = [wish_ledger(&requests, Some(ContributionStatus::Admitted))?];
        let id = done[0].contributions[0].id;
        let mut noted = requests.clone();
        noted.wishes[0] = requests.wishes[0].closed(AssistantWishState::Accepted, Some(id));
        assert!(noted.valid_for(&scope()?));
        for requests in [&requests, &noted] {
            assert_eq!(settled_wish(requests, &done, &accept, 11)?, Decision::Done);
            assert_eq!(
                settled_wish(requests, &done, &decline, 11)?,
                Decision::Conflict(Some(2))
            );
            let rows = wishes(requests, &done, at(11)?);
            assert!(rows[0].state == AssistantWishState::Accepted && rows[0].brief.is_none());
            assert_eq!(rows[0].contribution, Some(id.to_string()));
            // It counts once.
            let row = &requests.grants[0];
            let mark = mark(&scope()?, &row.id)?;
            assert_eq!(requests.count(row, &mark, &done, at(11)?), 1);
        }
        let request = requests.wishes[0].accepted(&done).ok_or("request")?;
        assert!(request == done[0].contributions[0].receipt.request);
        assert!(requests.wishes[0].accepted(&granted).is_none());
        Ok(())
    }

    #[test]
    fn the_grant_of_a_wish_carries_no_other_request() -> TestResult {
        let requests = wished()?;
        let mut ledger = wish_ledger(&requests, None)?;
        let row = row(2)?;
        assert_eq!(open(&row, &book()?, std::slice::from_ref(&ledger))?, 0);
        // One that the owner wrote without a plan step does.
        ledger.grants[0].grant.artifact.digest = ContentDigest::of(b"route");
        assert_eq!(open(&row, &book()?, &[ledger])?, 1);
        Ok(())
    }

    #[test]
    fn all_texts_together_have_to_leave_room() -> TestResult {
        let mut requests = wished()?;
        let ledger = wish_ledger(&requests, None)?;
        let grant = &ledger.grants[0].grant;
        let id = requests.wishes.remove(0).request_id;
        let request = derived_request(grant, id, BRIEF).ok_or("request")?;
        let text = "x".repeat(24_000);
        assert!(all_leave_room(&request, &[&text]));
        assert!(!all_leave_room(&request, &[&text, &text, &text]));
        Ok(())
    }

    #[test]
    fn a_brief_that_the_ledger_refuses_never_gets_a_derived_grant() -> TestResult {
        let row = daily_row(3)?;
        let grant = derive(&row, &[])?;
        let id = format!("{}x", prefix(&mark(&scope()?, &row.id)?));
        let accepted = |brief: &str| -> TestResult<bool> {
            let request = derived_request(&grant, id.clone(), brief).ok_or("request")?;
            Ok(well_formed(&grant, &request))
        };
        assert!(accepted(BRIEF)? && accepted("Compare\n\tboth routes")?);
        for brief in [
            "Compare\r\nboth routes",
            "Compare \u{200e}both routes",
            "Compare\u{2028}both routes",
            "Compare\0both routes",
            " ",
        ] {
            assert!(!accepted(brief)?, "{brief:?}");
        }
        assert!(!accepted(&"x".repeat(ASSISTANT_BRIEF_BYTES + 1))?);
        Ok(())
    }

    #[test]
    fn a_withdrawal_ends_only_the_derived_grants_of_its_own_open_work() -> TestResult {
        let row = daily_row(3)?;
        let own = prefix(&mark(&scope()?, &row.id)?);
        let grant = derive(&row, &[])?;
        let ledger = |status| -> TestResult<TeamLedgerView> {
            Ok(view(
                &grant.team_id,
                vec![grant_row(grant.clone())?],
                vec![derived_row(&row, &grant, status)?],
            ))
        };
        for (status, ended) in [
            (ContributionStatus::Admitted, 1),
            (ContributionStatus::Pending, 1),
            (ContributionStatus::Failed, 0),
        ] {
            let views = [ledger(status)?];
            assert_eq!(derived_for(&views, &own).len(), ended);
            assert!(derived_for(&views, "peer-0123456789abcdef-").is_empty());
        }
        // The same work under a grant that the owner wrote goes on.
        let mut written = ledger(ContributionStatus::Admitted)?;
        written.team_id = "travel".into();
        assert!(derived_for(&[written], &own).is_empty());
        Ok(())
    }

    #[test]
    fn the_same_call_has_the_same_valid_id_and_finds_its_work() -> TestResult {
        let row = row(2)?;
        let mark = mark(&scope()?, &row.id)?;
        let tool = tool_name(&mark, row.purpose);
        assert!(tool.len() <= 64 && tool.starts_with("peer_review_"));
        let source = ItemId::new();
        let (route, map) = (ContentDigest::of(b"route"), ContentDigest::of(b"map"));
        let id = |source: &ItemId, brief: &str, artifacts: &[ContentDigest]| {
            request_id(&mark, source, &tool, brief, artifacts)
        };
        let first = id(&source, BRIEF, &[route, map])?;
        assert_eq!(first.len(), 62);
        assert!(!first.starts_with(PROPOSAL_PREFIX));
        assert_eq!(first, id(&source, BRIEF, &[map, route])?);
        assert_ne!(first, id(&source, "Other", &[route, map])?);
        assert_ne!(first, id(&ItemId::new(), BRIEF, &[route, map])?);

        let grant = review_grant(1, 500)?;
        let asked = change(&row, &grant, &source, BRIEF)?;
        assert_eq!(
            settled(
                &book()?,
                view("travel", vec![grant_row(grant.clone())?], vec![]),
                &asked
            )?,
            Decision::Ready
        );
        let stored = requested_row(&grant, &asked, ContributionStatus::Admitted)?;
        let views = [view(
            "travel",
            vec![grant_row(grant.clone())?],
            vec![stored.clone()],
        )];
        let (_, found) = earlier(&views, &first).ok_or("work")?;
        assert_eq!(found.work, stored.work);
        assert!(earlier(&views, "peer-other").is_none());
        // A repeated request is byte-identical, so the ledger finds it too.
        assert!(change(&row, &grant, &source, BRIEF)? == asked);
        let [repeated] = views;
        assert_eq!(settled(&book()?, repeated, &asked)?, Decision::Done);
        Ok(())
    }

    #[test]
    fn a_request_never_exceeds_one_of_its_limits() -> TestResult {
        let mut row = row(2)?;
        row.expires_at = Some(at(450)?);
        let grant = review_grant(1, 500)?;
        let limits = |row: &Stored| -> TestResult<(u64, u32, Timestamp)> {
            let change = change(row, &grant, &ItemId::new(), BRIEF)?;
            let Change::RequestContribution { spec, .. } = change else {
                return Err("request".into());
            };
            Ok((spec.max_tokens.get(), spec.wall_secs.get(), spec.deadline))
        };
        assert_eq!(limits(&row)?, (300, 100, at(450)?));
        row.max_tokens = revision(900)?;
        row.expires_at = None;
        assert_eq!(limits(&row)?, (400, 100, at(500)?));
        Ok(())
    }

    #[test]
    fn only_an_unused_current_grant_of_this_pair_and_purpose_is_used() -> TestResult {
        let row = row(2)?;
        let grant = review_grant(1, 500)?;
        let views = |grant: PeerReadGrant| -> TestResult<[TeamLedgerView; 1]> {
            Ok([view("travel", vec![grant_row(grant)?], vec![])])
        };
        assert_eq!(open(&row, &book()?, &views(grant.clone())?)?, 1);
        assert_eq!(open(&row, &book()?, &[])?, 0);

        let mut archived = book()?;
        groups::advance(&mut archived, &archive(1))?;
        assert_eq!(open(&row, &archived, &views(grant.clone())?)?, 0);

        let asked = change(&row, &grant, &ItemId::new(), BRIEF)?;
        let taken = requested_row(&grant, &asked, ContributionStatus::Failed)?;
        let spent = [view("travel", vec![grant_row(grant.clone())?], vec![taken])];
        assert_eq!(open(&row, &book()?, &spent)?, 0);

        let mut revoked = grant.clone();
        revoked.revoked = true;
        let mut plain = grant.clone();
        plain.work = None;
        let mut foreign = grant.clone();
        foreign.recipient.instance.key.instance_id = instance("three")?;
        let mut changed = grant.clone();
        changed.recipient.config_revision = revision(2)?;
        let mut analysis = grant.clone();
        if let Some(terms) = &mut analysis.work {
            terms.kind = AssistantContributionKind::Analysis;
        }
        // Both sides name the epoch before the last restart. Such a grant
        // stays void, while a standing permission derives one for this epoch.
        let mut earlier = grant.clone();
        earlier.issuer.instance.coordinator.epoch = revision(9)?;
        earlier.recipient.instance.coordinator.epoch = revision(9)?;
        for refused in [
            revoked,
            plain,
            foreign,
            changed,
            analysis,
            earlier,
            review_grant(1, 10)?,
        ] {
            assert_eq!(open(&row, &book()?, &views(refused)?)?, 0);
        }

        let withdrawn = Stored {
            revoked: true,
            ..row.clone()
        };
        let expired = Stored {
            expires_at: Some(at(10)?),
            ..row
        };
        for ended in [withdrawn, expired] {
            assert_eq!(open(&ended, &book()?, &views(grant.clone())?)?, 0);
        }
        Ok(())
    }

    #[test]
    fn the_artifacts_must_be_exactly_one_approved_set() -> TestResult {
        let approved = digests(&review_grant(1, 500)?);
        let (route, map) = (ContentDigest::of(b"route"), ContentDigest::of(b"map"));
        assert!(same_set(&approved, &[map, route]));
        for wrong in [
            vec![],
            vec![route],
            vec![route, route],
            vec![route, ContentDigest::of(b"other")],
            vec![route, map, ContentDigest::of(b"other")],
        ] {
            assert!(!same_set(&approved, &wrong));
        }
        Ok(())
    }

    #[test]
    fn a_changed_or_paused_assistant_is_not_asked() -> TestResult {
        let row = row(2)?;
        let (from, to) = (record("one")?, record("two")?);
        assert!(unchanged(&row, &from, &to, &|_| true));
        // One paused side is enough.
        for paused in ["one", "two"] {
            assert!(!unchanged(&row, &from, &to, &|record| {
                record.instance.instance_id.as_str() != paused
            }));
        }
        let mut configured = to.clone();
        configured.config_revision = revision(2)?;
        // A pause and its end change nothing else.
        assert!(unchanged(&row, &from, &configured, &|_| true));
        configured.canonical_session = SessionId::try_from_str("another-session")?;
        let mut defined = to.clone();
        defined.definition.revision = revision(2)?;
        let mut silent = to.clone();
        silent.model_route = None;
        for changed in [configured, defined, silent, record("three")?] {
            assert!(!unchanged(&row, &from, &changed, &|_| true));
        }
        Ok(())
    }

    #[test]
    fn a_restart_ends_a_written_grant_and_no_standing_permission() -> TestResult {
        let row = daily_row(3)?;
        let mut grant = review_grant(1, 500)?;
        for peer in [&mut grant.issuer, &mut grant.recipient] {
            peer.instance.coordinator.epoch = revision(9)?;
        }
        let views = [view("travel", vec![grant_row(grant)?], vec![])];
        assert_eq!(open(&row, &book()?, &views)?, 0);
        assert!(group_open(&row, &book()?, at(10)?));
        let derived = derive(&row, &views)?;
        let present = review_grant(1, 500)?.issuer.instance.coordinator;
        assert!(derived.issuer.instance.coordinator == present);
        assert!(derived.recipient.instance.coordinator == present);
        Ok(())
    }

    #[test]
    fn results_reach_only_the_assistant_that_issued_the_work() -> TestResult {
        let row = row(9)?;
        let own = [(prefix(&mark(&scope()?, &row.id)?), row.clone())];
        let issuer = review_grant(1, 500)?.issuer.instance.key;
        let mut rows = Vec::new();
        for occurrence in 1..=3 {
            let grant = review_grant(occurrence, 500)?;
            let asked = change(&row, &grant, &ItemId::new(), BRIEF)?;
            let mut found = requested_row(&grant, &asked, ContributionStatus::Failed)?;
            found.updated_at = Some(at(100 + i64::try_from(occurrence)?)?);
            rows.push(found);
        }
        rows[2].updated_at = None;
        // A request that the owner wrote.
        let grant = review_grant(7, 500)?;
        let written = ask(&grant, json!({}))?;
        let mut written = requested_row(&grant, &written, ContributionStatus::Failed)?;
        written.updated_at = Some(at(200)?);
        rows.push(written.clone());
        let views = |rows: &[TeamContributionRow]| vec![view("travel", vec![], rows.to_vec())];
        let shown = |rows: Vec<(TeamContributionRow, bool)>| -> Vec<(Option<Timestamp>, bool)> {
            rows.iter()
                .map(|(row, by_owner)| (row.updated_at, *by_owner))
                .collect()
        };
        // Nothing ends with its age, and an unknown time comes last.
        assert_eq!(
            shown(received(views(&rows), &own, &issuer)),
            [
                (Some(at(200)?), true),
                (Some(at(102)?), false),
                (Some(at(101)?), false),
                (None, false),
            ]
        );
        // Without its permission no own request is shown.
        assert_eq!(
            shown(received(views(&rows), &[], &issuer)),
            [(Some(at(200)?), true)]
        );
        let mut foreign = issuer.clone();
        foreign.instance_id = instance("two")?;
        assert!(received(views(&rows), &own, &foreign).is_empty());
        let incident = vec![view(INCIDENT_TEAM, vec![], rows.clone())];
        assert!(received(incident, &own, &issuer).is_empty());

        // The receipt names the sender, and unknown use stays unknown.
        written.tokens = None;
        let answer = Answer::of((written.clone(), true)).ok_or("answer")?;
        assert!(answer.by_owner && answer.receipt == written.id);
        assert_eq!(answer.target.as_str(), "two");
        assert_eq!((answer.state, answer.tokens), ("failed", None));

        // A revoked grant or a later step ends the view of the result.
        let results = [(written.id, written.revision)];
        assert!(still_approved(views(&rows), &results, &issuer));
        for approval in [ContributionApproval::Revoked, ContributionApproval::Missing] {
            let mut ended = written.clone();
            ended.approval = approval;
            assert!(!still_approved(views(&[ended]), &results, &issuer));
        }
        let mut moved = written;
        moved.revision = revision(9)?;
        assert!(!still_approved(views(&[moved]), &results, &issuer));
        assert!(!still_approved(vec![], &results, &issuer));

        // A withdrawal also ends the view of the answers.
        let mut requests = with(&[allow("reviews", 9)?])?;
        let grants = requests.grants.clone();
        assert!(unwithdrawn(&requests, &grants));
        advance(&mut requests, &withdraw("reviews", 1), None)?;
        assert!(!unwithdrawn(&requests, &grants));
        Ok(())
    }

    #[test]
    fn the_file_is_private_to_one_owner_and_a_damaged_one_is_refused() -> TestResult {
        let (temp, directory) = private_directory()?;
        let owner = scope()?;
        // The teams of an earlier version stay as they are.
        let groups = serde_json::to_vec(&book()?)?;
        std::fs::write(temp.path().join("groups.json"), &groups)?;
        assert!(read(&directory, &owner)?.grants.is_empty());
        assert_eq!(std::fs::read_dir(temp.path())?.count(), 1);

        let requests = with(&[allow("reviews", 3)?])?;
        let held = Held::open(&directory)?;
        assert!(matches!(Held::open(&directory), Err(HostError::Busy(_))));
        assert!(matches!(
            held.save(&requests, &|| false),
            Err(HostError::Revoked)
        ));
        assert!(read(&directory, &owner)?.grants.is_empty());
        held.save(&requests, &|| true)?;
        drop(held);
        assert!(read(&directory, &owner)?.grants == requests.grants);
        assert_eq!(std::fs::read(temp.path().join("groups.json"))?, groups);

        let mut foreign = owner.clone();
        foreign.user_id = "other".into();
        assert!(read(&directory, &foreign).is_err());
        let path = temp.path().join(FILE);
        let mut unknown = json!(requests);
        unknown["note"] = json!("extra");
        let mut twice = json!(requests);
        twice["grants"] = json!([requests.grants[0], requests.grants[0]]);
        for damaged in [unknown.to_string(), twice.to_string(), "{".into()] {
            std::fs::write(&path, damaged)?;
            assert!(read(&directory, &owner).is_err());
        }
        Ok(())
    }

    #[test]
    fn request_commands_name_both_assistants_and_every_limit() -> TestResult {
        use crate::cli::Cli;

        let accepted = |rest: &[&str]| {
            let base = ["harw", "uia", "team", "--device", "phone", "request"];
            Cli::try_parse_from(base.iter().chain(rest)).is_ok()
        };
        let allow = [
            "allow",
            "--instance",
            "one",
            "--to",
            "two",
            "--team",
            "travel",
            "--purpose",
            "review",
            "--mode",
            "one-task",
            "--max-tokens",
            "400",
            "--id",
            "reviews",
        ];
        assert!(accepted(&allow));
        for missing in (1..allow.len()).step_by(2) {
            let mut rest = allow.to_vec();
            rest.drain(missing..missing + 2);
            assert!(!accepted(&rest), "{rest:?}");
        }
        assert!(accepted(&["list", "--instance", "one"]));
        assert!(!accepted(&["list"]));
        let withdraw = ["withdraw", "--instance", "one", "--id", "reviews"];
        assert!(!accepted(&withdraw));
        assert!(accepted(&[&withdraw[..], &["--expected", "1"]].concat()));

        let command = |mode, max_requests| RequestCommand::Allow {
            instance: "one".into(),
            to: "two".into(),
            team: "travel".into(),
            purpose: Purpose::Review,
            mode,
            max_requests,
            max_tokens: NonZeroU64::MIN,
            expires_at: None,
            id: "reviews".into(),
            confirm: None,
        };
        assert!(command(Mode::OneTask, None).into_step().is_ok());
        for (mode, limit, counted_daily) in [(Mode::OneTask, 1, false), (Mode::Standing, 3, true)] {
            let (_, step) = command(mode, NonZeroU32::new(limit)).into_step()?;
            assert!(matches!(
                step,
                Step::Change(Change::AllowRequests { daily, .. }, None) if daily == counted_daily
            ));
        }
        assert!(command(Mode::Standing, None).into_step().is_err());
        assert!(command(Mode::AskFirst, None).into_step().is_err());
        let (_, step) = command(Mode::AskFirst, NonZeroU32::new(3)).into_step()?;
        assert!(matches!(
            step,
            Step::Change(
                Change::AllowRequests {
                    ask_first: true,
                    daily: false,
                    mode: AssistantRequestMode::Standing,
                    ..
                },
                None
            )
        ));
        assert!(
            command(Mode::Standing, NonZeroU32::new(3))
                .into_step()
                .is_ok()
        );
        for limit in [1, 101] {
            let limit = NonZeroU32::new(limit);
            assert!(command(Mode::Standing, limit).into_step().is_err());
        }
        assert!(
            command(Mode::OneTask, NonZeroU32::new(2))
                .into_step()
                .is_err()
        );
        Ok(())
    }
}
