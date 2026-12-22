//! The owner's permission for one assistant to ask another by itself.
//!
//! A permission only narrows. Every request uses up one existing, unused work
//! grant of the owner for the same pair, team and kind, and nothing here
//! creates, extends or revises such a grant. The request then takes the same
//! path as one that the owner wrote, so the recipient makes a single model
//! call without tools and cannot ask anyone in turn.
//!
//! The number of requests is read from the team ledger, whose entries are
//! never deleted. Each request ID starts with a mark of its permission, and
//! its rest follows from the call, so the same call finds the same work again.
//!
//! The lock of the file is held from the last check of a permission until the
//! ledger has the request. A withdrawal therefore comes before a request or
//! after it, and two requests cannot share the last free place.

use std::{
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
use harw_plan_bridge::team_contribution::{
    ContributionStatus, PeerReadGrant, TeamContributionRow, TeamError, TeamGrantRow,
    TeamLedgerView, contribution_handle,
};
use harw_protocol::uia::{
    ASSISTANT_BRIEF_BYTES, AssistantContributionKind, AssistantContributionResult,
    AssistantContributionSpec, AssistantCooperationChange as Change, AssistantInstanceId,
    AssistantInstanceRef, AssistantRequestGrant, AssistantRequestMode, AssistantScope,
    CoordinatorRef, DefinitionRef,
};
use harw_session_host::{
    AssistantAdmission, HostError, membership::VerifiedUserMembership, record::RecordStore,
    uia_catalog::PersonalUiaRecord, uia_grants::UNTIL_REVOKED,
};
use harw_types::{ContentDigest, DeviceId, ItemId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    LocalOwner, TeamSelection,
    contribution::{Launch, Submission, launch, submit_contribution},
    groups::{
        Asked, Assignment, Book, Decision, Owner, Team, busy, confirmed, digest, host_error,
        message, open_target, print, project_root, requested, team_limit,
    },
    matches_record, open_plan_at, owner_storage, with_team_epoch,
};
use crate::{
    cli::GlobalArgs,
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_provision::{INVALID_CONFIRMATION, open_private},
    personal_uia_workbench::setup::identity,
    session_serve::STATE_DIR_NAME,
};

const VERSION: u8 = 1;
const FILE: &str = "requests.json";
const LOCK: &str = ".requests.lock";
const MAX_BYTES: u64 = 256 * 1024;
/// Withdrawn permissions included, because no name is used twice.
const MAX_GRANTS: usize = 64;
/// Bounds how long a request waits for another short change of the file.
const LOCK_ATTEMPTS: u32 = 5;
const LOCK_PAUSE: Duration = Duration::from_millis(50);
/// Different sets of artifacts that one offer names.
const MAX_SETS: usize = 8;
const MAX_ANSWERS: usize = 4;
const ANSWER_AGE: SignedDuration = SignedDuration::from_hours(24);

#[derive(Args, Debug)]
pub(super) struct RequestArgs {
    #[command(subcommand)]
    command: RequestCommand,
}

#[derive(Subcommand, Debug)]
enum RequestCommand {
    /// Allow it. Without a confirmation this only shows the review.
    ///
    /// Every request still needs an unused `grant` with `work` terms for the
    /// same two assistants, team and purpose, and uses it up.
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
        /// Needed for `standing`. `one-task` always allows one request.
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
    /// Withdraw a permission. Work that was already accepted goes on.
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
    /// List the permissions of one assistant, also the withdrawn ones.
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
    OneTask,
}

/// The assistant exactly as the owner saw it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Party {
    instance: AssistantInstanceId,
    config_revision: NonZeroU64,
    definition: DefinitionRef,
}

impl Party {
    fn of(record: &PersonalUiaRecord) -> Self {
        Self {
            instance: record.instance.instance_id.clone(),
            config_revision: record.config_revision,
            definition: record.definition.clone(),
        }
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
        }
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
            revoked: self.revoked,
            used,
        }
    }
}

/// All permissions of one owner.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Requests {
    version: u8,
    owner: AssistantScope,
    grants: Vec<Stored>,
}

impl Requests {
    fn empty(owner: &AssistantScope) -> Self {
        Self {
            version: VERSION,
            owner: owner.clone(),
            grants: Vec::new(),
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
    format!("peer-{}-", &mark[..16])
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

fn used(views: &[TeamLedgerView], mark: &str) -> u32 {
    let prefix = prefix(mark);
    let count = views
        .iter()
        .flat_map(|view| &view.contributions)
        .filter(|row| asked_as(row).is_some_and(|id| id.starts_with(&prefix)))
        .count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Every permission of the owner with its use.
pub(super) fn listed(
    owner: &Owner<'_>,
    views: &[TeamLedgerView],
) -> Result<Vec<AssistantRequestGrant>, HostError> {
    stored(owner)?
        .grants
        .iter()
        .map(|row| Ok(row.listed(Some(used(views, &mark(owner.scope, &row.id)?)))))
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
                    && parties.is_none_or(|(from, to)| row.from == *from && row.to == *to);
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
        }
        _ => return Err(HostError::Revoked),
    }
    Ok(())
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
    advance(&mut requests, change, parties)?;
    match &records {
        Some((from, to)) => owner
            .catalog()?
            .with_exact_records(&[from, to], || held.save(&requests, live))?,
        // A withdrawal also has to work for an assistant that changed.
        None => held.save(&requests, live)?,
    }
    Ok(true)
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
                    (Mode::Standing, None) => {
                        return Err("A standing permission needs --max-requests.".into());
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
                        Mode::Standing => AssistantRequestMode::Standing,
                        Mode::OneTask => AssistantRequestMode::OneTask,
                    },
                    max_requests,
                    max_tokens,
                    expires_at,
                };
                (instance, Step::Change(change, confirm))
            }
        };
        if let Step::Change(change, _) = &step {
            change.validate().map_err(|_| {
                "Invalid permission. `one-task` allows exactly one request, `standing` 2 to 100, and each has at most 1000000 tokens."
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
    let views = owner.views(Timestamp::now()).ok();
    let rows = requests
        .grants
        .iter()
        .filter(|row| row.from.instance == record.instance.instance_id)
        .map(|row| {
            let mark = mark(owner.scope, &row.id)?;
            Ok(row.listed(views.as_deref().map(|views| used(views, &mark))))
        })
        .collect::<Result<Vec<_>, HostError>>()?;
    Ok(json!({ "requests": rows }))
}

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
            preview["recipient_model"] = json!(to.model_route);
            preview["disclosure"] = json!({
                "recipient_model_receives": ["brief", "artifacts_of_the_used_grant"],
                "asking_assistant_receives": "The answer enters its conversation and goes to its model.",
            });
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

/// Whether both assistants are still exactly the approved ones. `open` tells
/// whether an assistant accepts new work.
fn unchanged(
    row: &Stored,
    from: &PersonalUiaRecord,
    to: &PersonalUiaRecord,
    open: &dyn Fn(&PersonalUiaRecord) -> bool,
) -> bool {
    row.from == Party::of(from)
        && row.to == Party::of(to)
        && to.model_route.is_some()
        && [from, to]
            .into_iter()
            .all(|record| record.is_active() && open(record))
}

/// The unused work grants that this permission can use now. Those of an
/// earlier epoch are void, because a peer names its epoch.
fn usable<'v>(
    row: &Stored,
    book: &Book,
    views: &'v [TeamLedgerView],
    issuer: &AssistantInstanceRef,
    (from, to): (&PersonalUiaRecord, &PersonalUiaRecord),
    now: Timestamp,
) -> Vec<&'v TeamGrantRow> {
    let open = book.team(&row.group).is_some_and(|team| {
        !team.archived
            && team.content.deadline > now
            && [&row.from, &row.to].into_iter().all(|party| {
                let mut members = team.content.members.iter();
                members.any(|member| member.instance == party.instance)
            })
    });
    if !open || !row.current(now) {
        return Vec::new();
    }
    views
        .iter()
        .filter(|view| view.team_id == row.group)
        .flat_map(|view| {
            view.grants.iter().filter(move |found| {
                let grant = &found.grant;
                !grant.revoked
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

/// What one permission allows at this moment.
pub(crate) struct Offer {
    pub(crate) tool: String,
    pub(crate) target: AssistantInstanceId,
    pub(crate) purpose: AssistantContributionKind,
    pub(crate) mode: AssistantRequestMode,
    /// Requests that the permission still allows.
    pub(crate) remaining: u32,
    /// None means until it is withdrawn.
    pub(crate) expires_at: Option<Timestamp>,
    /// The artifacts of each unused grant.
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

/// One piece of work that an assistant asked for by itself.
pub(crate) struct Answer {
    pub(crate) work: WorkId,
    pub(crate) target: AssistantInstanceId,
    pub(crate) purpose: AssistantContributionKind,
    pub(crate) state: &'static str,
    /// Measured use. None if unknown, which is not zero.
    pub(crate) tokens: Option<u64>,
    /// The untrusted result of completed work.
    pub(crate) result: Option<AssistantContributionResult>,
}

impl Answer {
    fn of(row: TeamContributionRow) -> Option<Self> {
        Some(Self {
            state: state(&row),
            work: row.work?,
            target: row.receipt.request.recipient.instance.key.instance_id,
            purpose: row.receipt.request.work?.kind,
            tokens: row.tokens,
            result: row.output.map(|output| *output),
        })
    }
}

/// The recent work of one assistant under its open permissions.
pub(crate) struct Answers {
    /// Newest first.
    pub(crate) rows: Vec<Answer>,
    pub(crate) expires_at: Timestamp,
    grants: Vec<Stored>,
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
            let remaining = row.max_requests.get().saturating_sub(used(&views, &mark));
            if remaining == 0 {
                continue;
            }
            let Some(to) = self.recipient(&owner, row)? else {
                continue;
            };
            let pair = (&self.record, &to);
            let mut artifacts: Vec<Vec<ContentDigest>> = Vec::new();
            for found in usable(row, &book, &views, &self.instance, pair, now) {
                let named = digests(&found.grant);
                if artifacts.len() < MAX_SETS
                    && !artifacts.iter().any(|known| same_set(known, &named))
                {
                    artifacts.push(named);
                }
            }
            if artifacts.is_empty() {
                continue;
            }
            offers.push(Offer {
                tool: tool_name(&mark, row.purpose),
                target: row.to.instance.clone(),
                purpose: row.purpose,
                mode: row.mode,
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
        let granted = match stored {
            // An interrupted admission goes on under its own grant.
            Some((view, found)) => view
                .grants
                .iter()
                .find(|row| contribution_handle(&row.grant).is_ok_and(|id| id == found.id))
                .ok_or(Refusal::Unavailable)?,
            None if used(&views, &mark) >= row.max_requests.get() => {
                return Err(Refusal::Unavailable);
            }
            None => {
                let pair = (&self.record, &to);
                let open = usable(&row, &book, &views, &self.instance, pair, now);
                if open.is_empty() {
                    return Err(Refusal::Unavailable);
                }
                open.into_iter()
                    .find(|row| same_set(&digests(&row.grant), artifacts))
                    .ok_or(Refusal::Invalid)?
            }
        };
        let team = book.team(&row.group).ok_or(Refusal::Unavailable)?;
        let change = change_for(
            &row,
            granted,
            team.content.deadline,
            request_id.clone(),
            brief,
        )
        .ok_or(Refusal::Unavailable)?;
        change.validate().map_err(|_| Refusal::Invalid)?;
        let request = match requested(&book, &views, &change, self.instance(), now) {
            Asked::Open(assignment) => {
                let Assignment { request, .. } = *assignment;
                request
            }
            Asked::Stored(_) => return Err(Refusal::Unknown),
            Asked::Settled(_) => return Err(Refusal::Unavailable),
        };
        let deadline = request
            .work
            .as_deref()
            .map(|spec| spec.deadline)
            .ok_or(Refusal::Unavailable)?;

        let root = project_root(&self.home, &request.project).ok_or(Refusal::Unavailable)?;
        let plans = open_plan_at(&self.home, &self.profile, &root, &request.project)
            .map_err(|_| Refusal::Unavailable)?;
        let storage =
            owner_storage(&self.remote, self.identity, owner.scope, false).map_err(host_error)?;
        let limit = team_limit(&issuer, &row.group)?.ok_or(Refusal::Unavailable)?;
        let authority = LocalOwner {
            issuer: &issuer,
            recipient: &recipient,
            records: RecordStore::new(&self.remote.join("host")),
            plans: &plans,
            selection: TeamSelection::from(&request),
            starting: true,
            receipt_only: false,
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
        let work = match submit_contribution(&submission, &request) {
            Ok(work) => work,
            Err(error) => {
                tracing::warn!("a request to another assistant was not confirmed");
                return self.after_error(&owner, &request_id, &error);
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
    /// only called a refusal if the ledger proves that it does not.
    fn after_error(
        &self,
        owner: &Owner<'_>,
        request_id: &str,
        error: &TeamError,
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
            None => Err(match error {
                TeamError::Storage(StoreError::Contended { .. }) => Refusal::Busy,
                TeamError::Denied
                | TeamError::Conflict
                | TeamError::Budget
                | TeamError::Evidence => Refusal::Unavailable,
                _ => Refusal::Unknown,
            }),
        }
    }

    /// The recent work that this assistant asked for. None if there is none.
    /// An expired or withdrawn permission ends the view of its answers.
    pub(crate) fn answers(&self, now: Timestamp) -> Result<Option<Answers>, HostError> {
        let owner = self.owner();
        let mut own = Vec::new();
        for row in stored(&owner)?.grants {
            if row.current(now) && row.from.instance == *self.instance() {
                own.push((prefix(&mark(owner.scope, &row.id)?), row));
            }
        }
        if own.is_empty() {
            return Ok(None);
        }
        self.admitted(now)?;
        let rows = recent(owner.views(now)?, &own, &self.instance, now);
        if rows.is_empty() {
            return Ok(None);
        }
        let grants: Vec<Stored> = own
            .into_iter()
            .filter(|(prefix, _)| {
                rows.iter()
                    .any(|row| asked_as(row).is_some_and(|id| id.starts_with(prefix)))
            })
            .map(|(_, grant)| grant)
            .collect();
        Ok(Some(Answers {
            expires_at: grants
                .iter()
                .filter_map(|grant| grant.expires_at)
                .fold(self.expires_at, Ord::min),
            rows: rows.into_iter().filter_map(Answer::of).collect(),
            grants,
        }))
    }

    /// Whether these answers may still be shown to the asking assistant.
    pub(crate) fn still_allows(&self, answers: &Answers) -> bool {
        let now = Timestamp::now();
        now < answers.expires_at
            && self.admitted(now).is_ok()
            && stored(&self.owner()).is_ok_and(|requests| unwithdrawn(&requests, &answers.grants))
    }
}

/// Whether these permissions are still stored exactly as they were read.
fn unwithdrawn(requests: &Requests, grants: &[Stored]) -> bool {
    grants.iter().all(|grant| requests.grants.contains(grant))
}

/// The newest work under these permissions, each with its mark.
fn recent(
    views: Vec<TeamLedgerView>,
    own: &[(String, Stored)],
    issuer: &AssistantInstanceRef,
    now: Timestamp,
) -> Vec<TeamContributionRow> {
    let since = now.checked_sub(ANSWER_AGE).unwrap_or(Timestamp::MIN);
    let mut rows: Vec<TeamContributionRow> = views
        .into_iter()
        .flat_map(|view| view.contributions)
        .filter(|row| {
            row.work.is_some()
                && row.updated_at.is_some_and(|at| at > since)
                && row.receipt.request.issuer.instance.key == issuer.key
                && asked_as(row)
                    .is_some_and(|id| own.iter().any(|(prefix, _)| id.starts_with(prefix)))
        })
        .collect();
    rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    rows.truncate(MAX_ANSWERS);
    rows
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use clap::Parser as _;
    use harw_plan_bridge::team_plan::PROPOSAL_PREFIX;
    use harw_session_host::uia_catalog::PersonalUiaModelRoute;
    use harw_types::{ModelId, ProviderId, SessionId};

    use super::*;
    use crate::personal_uia_team::groups::{
        self,
        tests::{
            TestResult, archive, ask, at, book, grant_row, requested_row, review_grant, revision,
            scope, settled, view,
        },
    };

    const BRIEF: &str = "Compare both routes";

    fn instance(name: &str) -> TestResult<AssistantInstanceId> {
        Ok(AssistantInstanceId::parse(name)?)
    }

    /// The record behind one side of `review_grant`.
    fn record(name: &str) -> TestResult<PersonalUiaRecord> {
        let mut peer = review_grant(1, 500)?.issuer.instance;
        peer.key.instance_id = instance(name)?;
        Ok(PersonalUiaRecord {
            instance: peer.key,
            coordinator_node: peer.coordinator.node,
            coordinator_key: peer.coordinator.key_fingerprint,
            canonical_session: SessionId::new(),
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
        };
        change.validate()?;
        Ok(change)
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
        assert_eq!(used(&views, &mark_of(&row)?), 1);
        assert_eq!(used(&views, &mark_of(&other)?), 1);
        assert_eq!(used(&[], &mark_of(&row)?), 0);
        assert_eq!(row.listed(None).used, None);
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
        // Both sides name the epoch before the last restart.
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
    fn answers_are_recent_few_and_from_own_requests() -> TestResult {
        let row = row(9)?;
        let own = [(prefix(&mark(&scope()?, &row.id)?), row.clone())];
        let issuer = review_grant(1, 500)?.issuer.instance;
        let mut rows = Vec::new();
        for occurrence in 1..=6 {
            let grant = review_grant(occurrence, 500)?;
            let asked = change(&row, &grant, &ItemId::new(), BRIEF)?;
            let mut found = requested_row(&grant, &asked, ContributionStatus::Failed)?;
            found.updated_at = Some(at(100 + i64::try_from(occurrence)?)?);
            rows.push(found);
        }
        rows[5].updated_at = None;
        // A request that the owner wrote.
        let grant = review_grant(7, 500)?;
        let written = ask(&grant, json!({}))?;
        let mut written = requested_row(&grant, &written, ContributionStatus::Failed)?;
        written.updated_at = Some(at(200)?);
        rows.push(written);
        let views = |rows: Vec<TeamContributionRow>| vec![view("travel", vec![], rows)];
        let times = |rows: &[TeamContributionRow]| -> Vec<Option<Timestamp>> {
            rows.iter().map(|row| row.updated_at).collect()
        };
        let found = recent(views(rows.clone()), &own, &issuer, at(300)?);
        let expected: Vec<_> = [105, 104, 103, 102]
            .into_iter()
            .map(|second| at(second).map(Some))
            .collect::<TestResult<_>>()?;
        assert_eq!(times(&found), expected);
        assert!(recent(views(rows.clone()), &own, &issuer, at(200_000)?).is_empty());
        assert!(recent(views(rows.clone()), &[], &issuer, at(300)?).is_empty());
        let mut foreign = issuer;
        foreign.key.instance_id = instance("two")?;
        assert!(recent(views(rows), &own, &foreign, at(300)?).is_empty());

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
        assert!(command(Mode::Standing, None).into_step().is_err());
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
