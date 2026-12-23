//! Single-writer accounting under each local owner. This is a grant and
//! reservation journal. The actual work and final result live in JobStore.
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::ErrorKind,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath};
use harw_job_store::{RecordLock, RecordStore};
use harw_plan_bridge::team_contribution::{
    ContributionResult, MAX_TEAM_BYTES, TeamError, TeamResult, check_result,
};
use harw_protocol::{
    internal_probe::peer_work::{
        Action, PeerAncestor, Receipt, State, TextReview, Ticket, WorkUse,
    },
    uia::{AssistantInstanceKey, AssistantResultGap as Gap, AssistantScope},
};
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::{ContentDigest, DeviceId, WorkId};
use serde::{Deserialize, Serialize};

use super::super::{
    EvidenceDirectory, Target, checked_bytes, open_private, open_team_directory, private_child,
};
use super::{
    Side,
    grant::{Grant, MAX_PARALLEL},
    jobs,
};
use crate::{
    personal_uia_grant::GrantTerm,
    personal_uia_lifecycle::retirement::{
        Found, Holding, OpenWorkState, Outcome, WorkItem, WorkKind, actor, still_current,
    },
};

const ROOT: &str = "personal-uia-peer-v1";
const CHECKPOINTS: &str = "personal-uia-peer-checkpoints-v1";
const LOCK: &str = "reservations";
const MAX_ENTRIES: usize = 256;
const MAX_JOURNAL: usize = 2 * 1024 * 1024;
/// A new analysis or review leaves this much room, so that every open entry
/// can still be settled.
const JOURNAL_RESERVE: usize = 256 * 1024;
/// Results received as origin. The ledger only keeps their digest.
const RESULTS: &str = "results";
// Keep capacity available for another local instance, even when a
// coordinator attempts to reserve its maximum across several teams.
const MAX_INSTANCE_PARALLEL: usize = MAX_PARALLEL / 2;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub device: DeviceId,
    pub membership_revision: u64,
    pub device_key: [u8; 32],
}

/// The owner asked for delivery until there is an outcome.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Handover {
    /// The project directory for the check of the plan or goal. It never
    /// leaves this host.
    pub root: PathBuf,
    pub requested_at: jiff::Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub grant: Grant,
    pub side: Side,
    pub owner: Binding,
    pub ticket: Ticket,
    pub authorized_epoch: NonZeroU64,
    pub revoked: bool,
    pub reserved: bool,
    pub cancel_requested: bool,
    #[serde(default)]
    pub execution_requested: bool,
    #[serde(default)]
    pub awaiting_receipt: Option<Action>,
    pub receipt: Option<Receipt>,
    /// When the last request or receipt was recorded here. None in older entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_at: Option<jiff::Timestamp>,
    /// Neither a permission nor a sent request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover: Option<Handover>,
}

impl Entry {
    pub fn status(&self) -> State {
        self.receipt.as_ref().map_or(State::Unseen, |r| r.status)
    }

    pub fn charged(&self) -> u64 {
        if !self.reserved {
            return 0;
        }
        match self.status() {
            State::CancelledBeforeAdmission
            | State::Cancelled { started: false, .. }
            | State::Declined { .. } => 0,
            State::Reviewed { review, .. } => u64::from(review.bytes),
            _ => u64::from(self.grant.allowance()),
        }
    }

    /// Whether an analysis or review may have used, or may still use, its
    /// limits.
    fn holds_limits(&self) -> bool {
        self.reserved
            && self.grant.work().is_some()
            && !matches!(
                self.status(),
                State::CancelledBeforeAdmission
                    | State::Cancelled { started: false, .. }
                    | State::Declined { .. }
            )
    }

    /// Tokens that count against the request that this one came from. Open,
    /// uncertain and unmeasured work counts with its whole limit. A failure
    /// that used more than that counts no further, so that recording it can
    /// never make the ledger invalid.
    pub fn reserved_tokens(&self) -> u64 {
        let Some(spec) = self.grant.work().filter(|_| self.holds_limits()) else {
            return 0;
        };
        let limit = spec.max_tokens.get();
        match self.status() {
            State::Completed { used, .. }
            | State::Failed {
                used: Some(used), ..
            } => used.tokens.unwrap_or(limit).min(limit),
            _ => limit,
        }
    }

    /// Nobody measures the cost, so the whole limit stays reserved.
    fn reserved_cost(&self) -> u64 {
        self.grant
            .limits
            .as_ref()
            .filter(|_| self.holds_limits())
            .and_then(|limits| limits.max_cost_micro_usd)
            .map_or(0, NonZeroU64::get)
    }

    /// The use of an analysis or review. None while it is not known, which is
    /// distinct from zero for work that never started.
    pub fn used(&self) -> Option<WorkUse> {
        self.grant.work()?;
        match self.status() {
            State::Completed { used, .. } => Some(used),
            State::Failed { used, .. } => used,
            State::CancelledBeforeAdmission
            | State::Cancelled { started: false, .. }
            | State::Declined { .. } => Some(WorkUse {
                tokens: Some(0),
                wall_secs: 0,
            }),
            _ => None,
        }
    }

    fn validate(&self, owner: &AssistantScope) -> TeamResult<()> {
        let local = &self.grant.party(self.side).instance;
        let state = self.status();
        let work = self.grant.work();
        if &local.key.scope != owner
            || self.authorized_epoch < local.coordinator.epoch
            || self.ticket != self.grant.ticket()?
            || self.owner.membership_revision == 0
            || self.owner.device_key == [0; 32]
            || (self.side == Side::Recipient
                && (self.execution_requested || self.awaiting_receipt.is_some()))
            || self.handover.as_ref().is_some_and(|handover| {
                self.side != Side::Origin || work.is_none() || !handover.root.is_absolute()
            })
            || (self.execution_requested
                && (work.is_some() || !self.reserved || state.placement().is_none()))
            || (self.side == Side::Origin
                && work.is_none()
                && matches!(state, State::Reviewed { .. } | State::Failed { .. })
                && !self.execution_requested)
            || self.awaiting_receipt.is_some_and(|action| {
                state.terminal()
                    || match action {
                        Action::Inspect => true,
                        Action::Admit => !self.reserved || self.cancel_requested,
                        Action::Execute { placement } => {
                            !self.execution_requested
                                || self.cancel_requested
                                || state.placement() != Some(placement)
                        }
                        Action::Cancel => !self.cancel_requested || !self.grant.allow_origin_cancel,
                    }
            })
            || (!self.reserved
                && !matches!(
                    state,
                    State::Unseen
                        | State::CancelledBeforeAdmission
                        | State::Waiting
                        | State::Declined { .. }
                ))
            || self.receipt.as_ref().is_some_and(|receipt| {
                receipt.ticket != self.ticket
                    || !receipt.authentic()
                    || receipt.output.is_some()
                    || !receipt.status.speaks(self.grant.wire())
            })
            || matches!(
                (state, work),
                (State::Completed { used, .. }, Some(spec))
                    if used.tokens.is_some_and(|tokens| tokens > spec.max_tokens.get())
            )
            || state.placement().is_some_and(|p| {
                p.lease_epoch != NonZeroU64::MIN
                    || p.lease_commitment.as_bytes() == &[0u8; 32]
                    || p.expires_at > self.grant.expires_at
            })
            || matches!(
                state,
                State::Cancelled {
                    placement: None,
                    started: true
                }
            )
        {
            return Err(TeamError::InvalidLedger);
        }
        if let State::Reviewed { review, .. } = state {
            let artifact = self.grant.request.artifact;
            if review.artifact != artifact.digest
                || review.bytes > artifact.max_bytes.get()
                || review.lines > review.bytes
                || review.longest_line_bytes > review.bytes
                || review.trailing_whitespace_lines > review.lines
                || (review.bytes == 0 && review.final_newline)
            {
                return Err(TeamError::InvalidLedger);
            }
        }
        Ok(())
    }

    // Late or conflicting messages cannot overwrite newer evidence, change
    // leases, or release a reservation held for an uncertain execution.
    fn accepts(&self, next: State) -> bool {
        let prior = self.status();
        if prior == next {
            return true;
        }
        if prior.terminal()
            || (prior.placement().is_some() && prior.placement() != next.placement())
        {
            return false;
        }
        match prior {
            State::Unseen => true,
            State::Waiting => !matches!(next, State::Unseen),
            State::Reserved => !matches!(
                next,
                State::Unseen | State::Waiting | State::Declined { .. }
            ),
            State::Running { .. } => {
                matches!(next, State::Uncertain { .. })
                    || (next.terminal() && !matches!(next, State::Cancelled { started: false, .. }))
            }
            State::Placed { .. } => true,
            State::Uncertain { .. } => {
                next.terminal() && !matches!(next, State::Cancelled { started: false, .. })
            }
            _ => false,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ledger {
    version: u8,
    owner: AssistantScope,
    pub entries: Vec<Entry>,
}

#[derive(Default)]
struct Usage {
    bytes: u64,
    active: usize,
}

impl Usage {
    fn add(&mut self, entry: &Entry, bytes: u64, active: usize) -> TeamResult<()> {
        self.bytes = self
            .bytes
            .checked_add(entry.charged())
            .ok_or(TeamError::Budget)?;
        self.active += usize::from(entry.reserved && !entry.status().terminal());
        if self.bytes > bytes || self.active > active {
            return Err(TeamError::Budget);
        }
        Ok(())
    }
}

impl Ledger {
    fn validate(&self) -> TeamResult<()> {
        if self.version != 1 || self.entries.len() > MAX_ENTRIES {
            return Err(TeamError::InvalidLedger);
        }
        let mut keys = HashSet::new();
        let mut teams = HashMap::new();
        let mut instances = HashMap::new();
        let mut total = Usage::default();
        for entry in &self.entries {
            entry.validate(&self.owner)?;
            let grant = &entry.grant;
            let request = &grant.request;
            let (initial, usage) = teams
                .entry(&request.team_id)
                .or_insert((grant, Usage::default()));
            if !keys.insert(entry.ticket.logical_key)
                || initial.request.project != request.project
                || initial.request.plan_id != request.plan_id
                || initial.team_bytes != grant.team_bytes
                || initial.team_parallel != grant.team_parallel
            {
                return Err(TeamError::Conflict);
            }
            usage.add(
                entry,
                grant.team_bytes.get(),
                grant.team_parallel.get() as usize,
            )?;
            instances
                .entry(&grant.party(entry.side).instance.key.instance_id)
                .or_insert_with(Usage::default)
                .add(entry, MAX_TEAM_BYTES, MAX_INSTANCE_PARALLEL)?;
            total.add(entry, MAX_TEAM_BYTES, MAX_PARALLEL)?;
        }
        self.validate_lineage()
    }

    /// The accepted request that this step of an ancestry names.
    pub fn parent(&self, step: &PeerAncestor) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|row| row.side == Side::Recipient && row.ticket.operation == step.operation)
    }

    /// An ancestry is only a claim. What this owner delegates further must
    /// come from exactly the request that it accepted, and everything that
    /// came from one request stays within the limits of that request.
    fn validate_lineage(&self) -> TeamResult<()> {
        let mut children = HashMap::new();
        for entry in &self.entries {
            if entry.side != Side::Origin {
                continue;
            }
            let Some((last, earlier)) = entry.grant.ancestry().split_last() else {
                continue;
            };
            let parent = self.parent(last).ok_or(TeamError::Conflict)?;
            if parent.grant.request.recipient.instance.key
                != entry.grant.request.issuer.instance.key
                || parent.grant.as_ancestor()? != *last
                || parent.grant.ancestry() != earlier
            {
                return Err(TeamError::Conflict);
            }
            let (_, tokens, cost) = children.entry(last.operation).or_insert((
                parent,
                parent.reserved_tokens(),
                parent.reserved_cost(),
            ));
            *tokens = tokens.saturating_add(entry.reserved_tokens());
            *cost = cost.saturating_add(entry.reserved_cost());
        }
        for (parent, tokens, cost) in children.values() {
            let tokens_left = parent
                .grant
                .work()
                .is_some_and(|spec| *tokens <= spec.max_tokens.get());
            let cost_left = parent
                .grant
                .limits
                .as_ref()
                .and_then(|limits| limits.max_cost_micro_usd)
                .is_none_or(|limit| *cost <= limit.get());
            if !tokens_left || !cost_left {
                return Err(TeamError::Budget);
            }
        }
        Ok(())
    }
}

pub(super) struct Journal {
    store: RecordStore<()>,
    _guard: RecordLock,
    directory: File,
    checkpoints: RecordStore<()>,
    checkpoints_path: PathBuf,
    checkpoints_directory: File,
    checkpoint_key: String,
    _checkpoint_guard: RecordLock,
    pub root: PathBuf,
    ledger: Ledger,
}

fn same_directory(path: &Path, pinned: &File) -> bool {
    let Ok(a) = pinned.metadata() else {
        return false;
    };
    let Ok(b) = open_private(path).and_then(|d| d.metadata()) else {
        return false;
    };
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

fn directory(parent: &File, name: &str, create: bool) -> TeamResult<File> {
    (if create {
        private_child(parent, name)
    } else {
        open_team_directory(parent, name)
    })
    .map_err(|_| TeamError::Evidence)
}

fn owner_key(owner: &AssistantScope) -> TeamResult<String> {
    let scope = serde_json::to_vec(&("harw.peer-work.owner/v1", owner))?;
    Ok(ContentDigest::of(&scope).to_string())
}

/// The directory of one owner's ledger and jobs. It is not created here.
pub(super) fn owner_root(base: &Path, owner: &AssistantScope) -> TeamResult<PathBuf> {
    Ok(base.join(ROOT).join(owner_key(owner)?))
}

/// Read the ledger without its locks and without creating a file. A save in
/// progress leaves a mismatch with the checkpoint and is refused. As in
/// [`Journal::at`], a ledger exists only once one of the two files does.
pub(super) fn stored(base: &Path, owner: &AssistantScope) -> TeamResult<Option<Ledger>> {
    let key = owner_key(owner)?;
    let read = |path: PathBuf, kind: &str, id: &str| -> TeamResult<Option<Vec<u8>>> {
        match open_private(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(TeamError::Evidence),
        }
        match RecordStore::<()>::open_existing_ambient(&path)? {
            Some(store) => Ok(store.read_sidecar(kind, id)?),
            None => Ok(None),
        }
    };
    let snapshot = || -> TeamResult<_> {
        Ok((
            read(base.join(ROOT).join(&key), "peer", LOCK)?,
            read(base.join(CHECKPOINTS), "owner", &key)?,
        ))
    };
    let before = snapshot()?;
    let ledger: Ledger = match &before {
        (None, None) => return Ok(None),
        (Some(data), Some(checkpoint))
            if data.len() <= MAX_JOURNAL
                && checkpoint.as_slice() == ContentDigest::of(data).as_bytes().as_slice() =>
        {
            serde_json::from_slice(data)?
        }
        _ => return Err(TeamError::InvalidLedger),
    };
    if ledger.owner != *owner {
        return Err(TeamError::Denied);
    }
    ledger.validate()?;
    if snapshot()? != before {
        return Err(TeamError::Conflict);
    }
    Ok(Some(ledger))
}

/// The stored results of one owner, read without a lock. Creates nothing.
pub(super) struct Results(Option<RecordStore<()>>);

/// Open them after the ledger. [`Journal::record`] writes a text before its
/// receipt, so a receipt from [`stored`] already has its text.
pub(super) fn results(base: &Path, owner: &AssistantScope) -> TeamResult<Results> {
    let root = owner_root(base, owner)?;
    match open_private(&root) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Results(None)),
        Err(_) => return Err(TeamError::Evidence),
    }
    Ok(Results(RecordStore::open_existing_ambient(&root)?))
}

impl Results {
    /// The untrusted text that this origin received.
    pub fn read(&self, entry: &Entry) -> Result<ContributionResult, Gap> {
        let text = match &self.0 {
            Some(store) => store
                .read_sidecar(RESULTS, &entry.ticket.operation.to_string())
                .map_err(|_| Gap::Damaged)?,
            None => None,
        };
        checked_result(entry, text)
    }
}

/// `text` is what is stored, and only exactly what the receipt names passes.
fn checked_result(entry: &Entry, text: Option<Vec<u8>>) -> Result<ContributionResult, Gap> {
    let (State::Completed { result, bytes, .. }, Some(spec)) = (entry.status(), entry.grant.work())
    else {
        return Err(Gap::Missing);
    };
    let text = text.ok_or(Gap::Missing)?;
    if u32::try_from(text.len()) != Ok(bytes) || ContentDigest::of(&text) != result {
        return Err(Gap::Damaged);
    }
    serde_json::from_slice(&text)
        .ok()
        .filter(|output| check_result(spec, output))
        .ok_or(Gap::Damaged)
}

pub(super) fn belongs(entry: &Entry, instance: &AssistantInstanceKey) -> bool {
    entry.grant.party(entry.side).instance.key == *instance
}

/// Work which still holds a reservation. An origin that has asked for a step
/// cannot know its result before the receipt arrives.
fn open_state(entry: &Entry) -> Option<OpenWorkState> {
    let status = entry.status();
    if !entry.reserved || status.terminal() {
        return None;
    }
    if entry.awaiting_receipt.is_some() || entry.execution_requested {
        return Some(OpenWorkState::Uncertain);
    }
    Some(match status {
        State::Waiting | State::Reserved => OpenWorkState::Queued,
        State::Placed { .. } | State::Running { .. } => OpenWorkState::Running,
        _ => OpenWorkState::Uncertain,
    })
}

fn holdings(ledger: &Ledger, instance: &AssistantInstanceKey) -> Found {
    let mut found = Found::default();
    for entry in ledger.entries.iter().filter(|row| belongs(row, instance)) {
        if let Some(state) = open_state(entry) {
            found.work.push(WorkItem {
                work: entry.ticket.work_id.as_str().to_owned(),
                kind: WorkKind::Peer,
                state,
                attempt: u64::from(entry.ticket.attempt.get()),
                // Only the executing side can prove a stop.
                settleable: entry.side == Side::Recipient,
            });
        }
        if !entry.revoked {
            let kind = match entry.side {
                Side::Origin => "peer_origin",
                Side::Recipient => "peer_recipient",
            };
            found.holdings.push(Holding {
                revision: Some(entry.grant.revision(entry.side).get()),
                term: Some(GrantTerm::new(Some(entry.grant.expires_at))),
                ..Holding::ends(kind, entry.ticket.operation.to_string())
            });
        }
    }
    found
}

fn outcome(status: State) -> Option<Outcome> {
    Some(match status {
        State::CancelledBeforeAdmission
        | State::Cancelled { started: false, .. }
        | State::Declined { .. } => Outcome::Cancelled,
        State::Cancelled { started: true, .. } => Outcome::Stopped,
        State::Reviewed { .. } | State::Completed { .. } => Outcome::Completed,
        State::Failed { .. } => Outcome::Failed,
        State::Unseen
        | State::Waiting
        | State::Reserved
        | State::Placed { .. }
        | State::Running { .. }
        | State::Uncertain { .. } => return None,
    })
}

pub(super) fn unavailable(_: TeamError) -> HostError {
    HostError::Storage("Die Freigaben für andere Gateways sind nicht verfügbar.".into())
}

/// The retirement holds the membership, the epoch and the exact paused record.
/// These paths only reduce, so no device grant is required.
impl Target {
    /// Grants and open work with other gateways, read without a lock.
    pub(crate) fn peer_holdings(&self, record: &PersonalUiaRecord) -> Result<Found, HostError> {
        let ledger = stored(self.remote_dir(), &record.instance.scope).map_err(unavailable)?;
        Ok(ledger.map_or_else(Found::default, |ledger| holdings(&ledger, &record.instance)))
    }

    /// Stop one accepted contribution. If it finished first, its unchanged
    /// result is returned.
    pub(crate) fn settle_peer_work(
        &self,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
        work: &str,
    ) -> Result<Outcome, HostError> {
        let mut journal = Journal::open(self, false).map_err(unavailable)?;
        let index = journal
            .ledger
            .entries
            .iter()
            .position(|row| {
                belongs(row, &record.instance)
                    && row.side == Side::Recipient
                    && row.ticket.work_id.as_str() == work
            })
            .ok_or(HostError::Revoked)?;
        if epoch < journal.entry(index).map_err(unavailable)?.authorized_epoch {
            return Err(HostError::Revoked);
        }
        let stop = Some(actor(self));
        let receipt = jobs::handle(&mut journal, index, Action::Cancel, stop, &|| {
            still_current(self)
        })
        .map_err(unavailable)?;
        outcome(receipt.status).ok_or(HostError::Revoked)
    }

    /// Withdraw every grant of this assistant. Charges, receipts and kept work
    /// stay in the ledger.
    pub(crate) fn withdraw_peer_grants(
        &self,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
    ) -> Result<(), HostError> {
        // Opening creates lock files, so an unused journal stays untouched.
        if self.peer_holdings(record)?.holdings.is_empty() {
            return Ok(());
        }
        let mut journal = Journal::open(self, false).map_err(unavailable)?;
        withdraw(&mut journal, &record.instance, epoch)?;
        journal.save(&|| still_current(self)).map_err(unavailable)
    }
}

fn withdraw(
    journal: &mut Journal,
    instance: &AssistantInstanceKey,
    epoch: NonZeroU64,
) -> Result<(), HostError> {
    for entry in &mut journal.ledger.entries {
        if belongs(entry, instance) {
            if epoch < entry.authorized_epoch {
                return Err(HostError::Revoked);
            }
            entry.revoked = true;
        }
    }
    Ok(())
}

impl Journal {
    pub fn open(target: &Target, create: bool) -> TeamResult<Self> {
        let remote = open_private(target.remote_dir()).map_err(|_| TeamError::Denied)?;
        let metadata = remote.metadata().map_err(|_| TeamError::Denied)?;
        if (metadata.dev(), metadata.ino())
            != target.directory_identity().map_err(|_| TeamError::Denied)?
        {
            return Err(TeamError::Denied);
        }
        Self::at(
            &remote,
            target.remote_dir(),
            &target.record().instance.scope,
            create,
        )
    }

    pub fn at(
        remote: &File,
        base: &Path,
        owner: &AssistantScope,
        create: bool,
    ) -> TeamResult<Self> {
        let key = owner_key(owner)?;
        let root = base.join(ROOT).join(&key);
        let checkpoints_path = base.join(CHECKPOINTS);
        let checkpoints_directory = directory(remote, CHECKPOINTS, create)?;
        if !same_directory(&checkpoints_path, &checkpoints_directory) {
            return Err(TeamError::Denied);
        }
        let checkpoints =
            RecordStore::open_existing_ambient(&checkpoints_path)?.ok_or(TeamError::Denied)?;
        let checkpoint_guard = checkpoints.lock(&key)?;
        let checkpoint = checkpoints.read_sidecar("owner", &key)?;
        let parent = directory(remote, ROOT, create)?;
        let pinned = directory(&parent, &key, create)?;
        if !same_directory(&root, &pinned) {
            return Err(TeamError::Denied);
        }
        let _jobs = directory(&pinned, "jobs", create)?;
        let store = if create {
            RecordStore::create_ambient(&root)?
        } else {
            RecordStore::open_existing_ambient(&root)?.ok_or(TeamError::Denied)?
        };
        let guard = store.lock(LOCK)?;
        let ledger: Ledger = match store.read_sidecar("peer", LOCK)? {
            Some(data)
                if data.len() <= MAX_JOURNAL
                    && checkpoint.as_deref()
                        == Some(ContentDigest::of(&data).as_bytes().as_slice()) =>
            {
                serde_json::from_slice(&data)?
            }
            None if create && checkpoint.is_none() => Ledger {
                version: 1,
                owner: owner.clone(),
                entries: Vec::new(),
            },
            _ => return Err(TeamError::InvalidLedger),
        };
        if ledger.owner != *owner
            || !same_directory(&root, &pinned)
            || !same_directory(&checkpoints_path, &checkpoints_directory)
        {
            return Err(TeamError::Denied);
        }
        ledger.validate()?;
        Ok(Self {
            store,
            _guard: guard,
            directory: pinned,
            checkpoints,
            checkpoints_path,
            checkpoints_directory,
            checkpoint_key: key,
            _checkpoint_guard: checkpoint_guard,
            root,
            ledger,
        })
    }

    pub fn save(&self, current: &dyn Fn() -> bool) -> TeamResult<()> {
        self.ledger.validate()?;
        let data = serde_json::to_vec(&self.ledger)?;
        if data.len() > MAX_JOURNAL {
            return Err(TeamError::Budget);
        }
        let guard = || {
            if current()
                && same_directory(&self.root, &self.directory)
                && same_directory(&self.checkpoints_path, &self.checkpoints_directory)
            {
                Ok(())
            } else {
                Err(TeamError::Denied)
            }
        };
        // A crash between these two durable writes leaves an unusable
        // mismatch. It never authorizes fresh spending or a new ledger.
        self.store
            .write_sidecar_checked("peer", LOCK, &data, guard)?;
        self.checkpoints.write_sidecar_checked(
            "owner",
            &self.checkpoint_key,
            ContentDigest::of(&data).as_bytes(),
            guard,
        )
    }

    pub fn index(&self, ticket: &Ticket, side: Side) -> TeamResult<usize> {
        self.ledger
            .entries
            .iter()
            .position(|row| row.ticket == *ticket && row.side == side)
            .ok_or(TeamError::Denied)
    }

    pub fn entry(&self, index: usize) -> TeamResult<&Entry> {
        self.ledger.entries.get(index).ok_or(TeamError::Denied)
    }

    /// Admitted analyses and reviews of this assistant that are not done.
    pub fn active_work(&self, instance: &AssistantInstanceKey) -> usize {
        self.ledger
            .entries
            .iter()
            .filter(|row| {
                row.side == Side::Recipient
                    && belongs(row, instance)
                    && row.grant.work().is_some()
                    && row.reserved
                    && !row.status().terminal()
            })
            .count()
    }

    pub fn for_work(&self, work: &WorkId) -> TeamResult<&Entry> {
        let mut matches = self
            .ledger
            .entries
            .iter()
            .filter(|row| row.ticket.work_id == *work);
        let entry = matches.next().ok_or(TeamError::Denied)?;
        if matches.next().is_some() {
            return Err(TeamError::Conflict);
        }
        Ok(entry)
    }

    pub fn entry_mut(&mut self, index: usize) -> TeamResult<&mut Entry> {
        self.ledger.entries.get_mut(index).ok_or(TeamError::Denied)
    }

    /// Approve one grant. `sources` names one local file for each artifact, in
    /// the order of the request.
    pub fn authorize(
        &mut self,
        grant: Grant,
        side: Side,
        owner: Binding,
        sources: &[PathBuf],
        current: &dyn Fn() -> bool,
    ) -> TeamResult<usize> {
        let ticket = grant.ticket()?;
        if sources.len() != grant.request.artifacts().count() {
            return Err(TeamError::Evidence);
        }
        if let Some(index) = self
            .ledger
            .entries
            .iter()
            .position(|row| row.ticket.logical_key == ticket.logical_key)
        {
            let old = self.entry(index)?;
            if old.side != side || old.owner != owner || old.grant != grant || old.revoked {
                return Err(TeamError::Conflict);
            }
            return Ok(index);
        }
        if self.ledger.entries.len() >= MAX_ENTRIES {
            return Err(TeamError::Budget);
        }
        let index = self.ledger.entries.len();
        self.ledger.entries.push(Entry {
            authorized_epoch: grant.party(side).instance.coordinator.epoch,
            grant,
            side,
            owner,
            ticket,
            revoked: false,
            reserved: false,
            cancel_requested: false,
            execution_requested: false,
            awaiting_receipt: None,
            receipt: None,
            changed_at: None,
            handover: None,
        });
        self.ledger.validate()?;
        if self.entry(index)?.grant.work().is_some()
            && serde_json::to_vec(&self.ledger)?.len() > MAX_JOURNAL - JOURNAL_RESERVE
        {
            return Err(TeamError::Budget);
        }
        let evidence = self.evidence(index, true)?;
        let evidence = EvidenceDirectory::new(&evidence)?;
        for (artifact, source) in self.entry(index)?.grant.request.artifacts().zip(sources) {
            evidence.publish(artifact, source, current)?;
        }
        self.save(current)?;
        Ok(index)
    }

    pub fn reserve(&mut self, index: usize, current: &dyn Fn() -> bool) -> TeamResult<()> {
        let entry = self.entry_mut(index)?;
        if entry.revoked || entry.cancel_requested || entry.status().terminal() {
            return Err(TeamError::Denied);
        }
        if !entry.reserved {
            entry.reserved = true;
            if let Err(error) = self.ledger.validate() {
                // Nothing was stored, so the caller may still answer the request.
                self.entry_mut(index)?.reserved = false;
                return Err(error);
            }
            self.save(current)?;
        }
        Ok(())
    }

    /// Keep delivering this request until it has an outcome. True if that is
    /// new. Nothing is reserved here, only [`Self::prepare`] does that.
    pub fn hand_over(
        &mut self,
        index: usize,
        root: &Path,
        current: &dyn Fn() -> bool,
    ) -> TeamResult<bool> {
        let row = self.entry_mut(index)?;
        if row.side != Side::Origin || row.revoked || row.grant.work().is_none() {
            return Err(TeamError::Denied);
        }
        if row.handover.is_some() {
            return Ok(false);
        }
        if row.cancel_requested || row.status().terminal() {
            return Err(TeamError::Denied);
        }
        row.handover = Some(Handover {
            root: root.to_owned(),
            requested_at: jiff::Timestamp::now(),
        });
        let fits = serde_json::to_vec(&self.ledger)?.len() <= MAX_JOURNAL - JOURNAL_RESERVE;
        if !fits {
            self.entry_mut(index)?.handover = None;
            return Err(TeamError::Budget);
        }
        self.save(current)?;
        Ok(true)
    }

    /// Work can only be delegated further while the request that it came from
    /// is approved and admitted.
    fn check_parent(&self, index: usize) -> TeamResult<()> {
        let Some(step) = self.entry(index)?.grant.ancestry().last() else {
            return Ok(());
        };
        let parent = self.ledger.parent(step).ok_or(TeamError::Conflict)?;
        if !parent.reserved
            || parent.revoked
            || parent.cancel_requested
            || !matches!(
                parent.status(),
                State::Reserved | State::Running { .. } | State::Completed { .. }
            )
        {
            return Err(TeamError::Denied);
        }
        Ok(())
    }

    /// Reserve and record the precise unresolved mutation before dialing.
    /// After an interrupted reply only an explicit lookup or stop may run.
    pub fn prepare(
        &mut self,
        index: usize,
        action: Action,
        current: &dyn Fn() -> bool,
    ) -> TeamResult<()> {
        if action == Action::Admit {
            self.check_parent(index)?;
        }
        let row = self.entry_mut(index)?;
        if row.side != Side::Origin || row.revoked || !current() {
            return Err(TeamError::Denied);
        }
        if action == Action::Inspect {
            return Ok(());
        }
        if row.status().terminal() || (row.awaiting_receipt.is_some() && action != Action::Cancel) {
            return Err(TeamError::Conflict);
        }
        match action {
            Action::Admit
                if !row.cancel_requested
                    && matches!(
                        row.status(),
                        State::Unseen | State::Waiting | State::Reserved
                    ) =>
            {
                row.reserved = true;
            }
            Action::Execute { placement }
                if row.grant.work().is_none()
                    && row.reserved
                    && !row.cancel_requested
                    && row.status() == (State::Placed { placement })
                    && jiff::Timestamp::now() < placement.expires_at =>
            {
                row.execution_requested = true;
            }
            Action::Cancel if row.grant.allow_origin_cancel => row.cancel_requested = true,
            _ => return Err(TeamError::Denied),
        }
        row.changed_at = Some(jiff::Timestamp::now());
        row.awaiting_receipt = Some(action);
        self.save(current)
    }

    pub fn record(
        &mut self,
        index: usize,
        mut receipt: Receipt,
        current: &dyn Fn() -> bool,
    ) -> TeamResult<()> {
        let entry = self.entry(index)?;
        if receipt.ticket != entry.ticket
            || !receipt.authentic()
            || !receipt.status.speaks(entry.grant.wire())
            || !entry.accepts(receipt.status)
        {
            return Err(TeamError::Conflict);
        }
        // The job of the recipient keeps the text. The origin has no job.
        let output = receipt.output.take();
        if entry.side == Side::Origin {
            if entry.grant.work().is_none()
                && matches!(
                    receipt.status,
                    State::Reviewed { .. } | State::Failed { .. }
                )
                && !entry.execution_requested
            {
                return Err(TeamError::Conflict);
            }
            if matches!(receipt.status, State::Completed { .. }) {
                let spec = entry.grant.work().ok_or(TeamError::Conflict)?;
                let output = output
                    .filter(|output| check_result(spec, output))
                    .ok_or(TeamError::Conflict)?;
                if entry.receipt.as_ref() != Some(&receipt) {
                    let commit = || {
                        if current() && same_directory(&self.root, &self.directory) {
                            Ok(())
                        } else {
                            Err(TeamError::Denied)
                        }
                    };
                    // Written first, so that a stored receipt has its text.
                    self.store.write_sidecar_checked(
                        RESULTS,
                        &entry.ticket.operation.to_string(),
                        &serde_json::to_vec(&output)?,
                        commit,
                    )?;
                }
            }
            if let State::Reviewed { review, .. } = receipt.status
                && self.review(index)? != review
            {
                return Err(TeamError::Evidence);
            }
        }
        let settled = entry
            .awaiting_receipt
            .is_some_and(|action| action != Action::Cancel || receipt.status.terminal());
        if entry.receipt.as_ref() != Some(&receipt) || settled {
            let entry = self.entry_mut(index)?;
            if settled {
                entry.awaiting_receipt = None;
            }
            entry.changed_at = Some(jiff::Timestamp::now());
            entry.receipt = Some(receipt);
            self.save(current)?;
        }
        Ok(())
    }

    /// The untrusted text that the origin received. None if there is none.
    pub fn result(&self, index: usize) -> TeamResult<Option<ContributionResult>> {
        let entry = self.entry(index)?;
        if !matches!(entry.status(), State::Completed { .. }) {
            return Ok(None);
        }
        if entry.side != Side::Origin {
            return Err(TeamError::Denied);
        }
        let text = self
            .store
            .read_sidecar(RESULTS, &entry.ticket.operation.to_string())?;
        checked_result(entry, text)
            .map(Some)
            .map_err(|_| TeamError::Evidence)
    }

    pub fn evidence(&self, index: usize, create: bool) -> TeamResult<File> {
        let key = self.entry(index)?.ticket.operation.to_string();
        let root = directory(&self.directory, "evidence", create)?;
        let pinned = directory(&root, &key, create)?;
        if !same_directory(&self.root.join("evidence").join(key), &pinned) {
            return Err(TeamError::Denied);
        }
        Ok(pinned)
    }

    pub fn review(&self, index: usize) -> TeamResult<TextReview> {
        let approved = self.entry(index)?.grant.request.artifact;
        let directory = self.evidence(index, false)?;
        let name = approved.digest.to_string();
        let file = open_beneath(directory.as_fd(), Path::new(&name), OpenMode::read_only())
            .map_err(|_| TeamError::Evidence)?;
        ensure_private_regular(&file).map_err(|_| TeamError::Evidence)?;
        let (bytes, read) = checked_bytes(file, &approved)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| TeamError::Evidence)?;
        let mut review = TextReview {
            artifact: read.digest,
            bytes: read.bytes,
            lines: 0,
            longest_line_bytes: 0,
            trailing_whitespace_lines: 0,
            final_newline: text.ends_with('\n'),
        };
        for line in text.lines() {
            review.lines += 1;
            review.longest_line_bytes = review
                .longest_line_bytes
                .max(u32::try_from(line.len()).map_err(|_| TeamError::Evidence)?);
            review.trailing_whitespace_lines += u32::from(line.ends_with([' ', '\t']));
        }
        Ok(review)
    }
}

#[cfg(test)]
mod retirement_tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn owner(user: &str) -> Result<AssistantScope, Box<dyn std::error::Error>> {
        Ok(AssistantScope {
            issuer: harw_types::NodeId::try_from_str("coordinator")?,
            issuer_key_fingerprint: [1; 32],
            tenant: harw_types::TenantId::try_from_str("tenant")?,
            user_id: user.into(),
        })
    }

    #[test]
    fn a_lone_or_changed_ledger_is_unreadable_and_reading_creates_nothing() -> TestResult {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let owner = owner("first")?;
        assert!(stored(root.path(), &owner)?.is_none());
        assert_eq!(fs::read_dir(root.path())?.count(), 0);

        let remote = open_private(root.path())?;
        let journal = Journal::at(&remote, root.path(), &owner, true)?;
        journal.save(&|| true)?;
        // The reader needs no lock, even while the journal is held.
        let ledger = stored(root.path(), &owner)?.ok_or("missing ledger")?;
        assert!(ledger.entries.is_empty());
        let file = journal.root.join("peer").join(format!("{LOCK}.json"));
        let checkpoint = root
            .path()
            .join(CHECKPOINTS)
            .join("owner")
            .join(format!("{}.json", journal.checkpoint_key));
        drop(journal);

        let bytes = fs::read(&file)?;
        fs::write(&file, [&bytes[..], b" "].concat())?;
        assert!(stored(root.path(), &owner).is_err());
        fs::write(&file, &bytes)?;
        assert!(stored(root.path(), &owner)?.is_some());
        fs::remove_file(&checkpoint)?;
        assert!(stored(root.path(), &owner).is_err());
        Ok(())
    }
}
