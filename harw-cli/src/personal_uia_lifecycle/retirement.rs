//! What retiring a personal assistant ends and what it keeps. The preview only
//! reads. A source that cannot be read stays `unknown`, is named and blocks the
//! confirmation. It is never shown as empty.
//!
//! A confirmed retirement is resumable. Its journal names every authority
//! before it ends, and the tombstone follows only once a second reading shows
//! nothing beyond the kept work. Transcripts, notes and receipts stay.

mod team;
mod work;

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::File,
    io::{self, Read as _},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use clap::ValueEnum;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_private_regular, open_beneath,
    open_dir_nofollow, same_file_at, write_atomic_at_with_outcome,
};
use harw_protocol::uia::AssistantInstanceKey;
use harw_session_host::{
    HostError,
    record::RecordStore,
    uia_catalog::{LifecycleChange, PersonalUiaCatalog, PersonalUiaRecord, PersonalUiaState},
};
use harw_types::{ApprovalActor, ContentDigest, PermissionTier};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) use work::unfinished_jobs;

use super::{
    PROJECT_PARTS, RECEIVER_REQUIRED, checkpoint, confirmation, project_memories, receiver, stored,
};
use crate::{
    personal_uia_cycle::require_local_writer,
    personal_uia_defense,
    personal_uia_grant::{GrantTerm, Target, active_device},
    personal_uia_memory,
    personal_uia_provision::{INVALID_CONFIRMATION, STORE, open_private},
};

/// A directory with more names is reported as unreadable.
pub(crate) const MAX_NAMES: usize = 4096;
const JOURNAL: &str = "retirement-v1.json";
const MAX_JOURNAL: u64 = 8 * 1024 * 1024;
const NEW_WORK: &str = "Es gibt neue offene Arbeit. Erstelle eine neue Vorschau ohne --confirm.";

/// One area of the inventory. An unreadable area has no items at all, which
/// is not the same as an empty list.
#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Source<T> {
    Known { items: Vec<T> },
    Unknown,
}

impl<T> Source<T> {
    fn join(parts: impl IntoIterator<Item = Option<Vec<T>>>) -> Self {
        let mut items = Vec::new();
        for part in parts {
            match part {
                Some(part) => items.extend(part),
                None => return Self::Unknown,
            }
        }
        Self::Known { items }
    }

    pub(crate) fn known(&self) -> Option<&[T]> {
        match self {
            Self::Known { items } => Some(items),
            Self::Unknown => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OpenWorkState {
    Queued,
    Running,
    Waiting,
    Uncertain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkKind {
    Cycle,
    WorkDriver,
    Reflection,
    Notebook,
    Peer,
    Team,
}

/// Work without a final result. A renewed lease does not change this row.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkItem {
    pub(crate) work: String,
    pub(crate) kind: WorkKind,
    pub(crate) state: OpenWorkState,
    /// The claim that is reviewed. Zero if the work was never claimed.
    pub(crate) attempt: u64,
    /// Whether this host can end the work. Otherwise it can only be kept.
    pub(crate) settleable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum After {
    Ends,
    Kept,
}

/// One grant, schedule or retained store, without its contents.
#[derive(Serialize)]
pub(crate) struct Holding {
    pub(crate) kind: &'static str,
    pub(crate) id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) state: Option<&'static str>,
    #[serde(flatten)]
    pub(crate) term: Option<GrantTerm>,
    /// Open work which decides about this row. It stays if that work is kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) work: Option<String>,
    pub(crate) after: After,
}

impl Holding {
    pub(crate) fn ends(kind: &'static str, id: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
            revision: None,
            state: None,
            term: None,
            work: None,
            after: After::Ends,
        }
    }

    pub(crate) fn kept(kind: &'static str, id: impl Into<String>) -> Self {
        Self {
            after: After::Kept,
            ..Self::ends(kind, id)
        }
    }
}

/// The rows of one store. `access` holds device rights kept beside its data.
#[derive(Default)]
pub(crate) struct Found {
    pub(crate) work: Vec<WorkItem>,
    pub(crate) holdings: Vec<Holding>,
    pub(crate) access: Vec<Holding>,
}

/// A failed store makes each of its areas unknown.
#[derive(Default)]
struct Parts {
    work: Option<Vec<WorkItem>>,
    holdings: Option<Vec<Holding>>,
    access: Option<Vec<Holding>>,
}

impl From<Result<Found, HostError>> for Parts {
    fn from(found: Result<Found, HostError>) -> Self {
        found.map_or_else(
            |_| Self::default(),
            |found| Self {
                work: Some(found.work),
                holdings: Some(found.holdings),
                access: Some(found.access),
            },
        )
    }
}

#[derive(Serialize)]
pub(crate) struct RetirementInventory {
    pub(crate) jobs: Source<WorkItem>,
    pub(crate) device_grants: Source<Holding>,
    pub(crate) peer_grants: Source<Holding>,
    pub(crate) groups: Source<Holding>,
    pub(crate) triggers: Source<Holding>,
    pub(crate) outreach: Source<Holding>,
    pub(crate) defense: Source<Holding>,
    pub(crate) shared: Source<Holding>,
    pub(crate) exports: Source<Holding>,
    pub(crate) recovery: Source<Holding>,
}

impl RetirementInventory {
    fn areas(&self) -> [(&'static str, &Source<Holding>); 9] {
        [
            ("device_grants", &self.device_grants),
            ("peer_grants", &self.peer_grants),
            ("groups", &self.groups),
            ("triggers", &self.triggers),
            ("outreach", &self.outreach),
            ("defense", &self.defense),
            ("shared", &self.shared),
            ("exports", &self.exports),
            ("recovery", &self.recovery),
        ]
    }

    /// Names of the areas which could not be read.
    pub(crate) fn unreadable(&self) -> Vec<&'static str> {
        self.jobs
            .known()
            .is_none()
            .then_some("jobs")
            .into_iter()
            .chain(
                self.areas()
                    .into_iter()
                    .filter_map(|(name, area)| area.known().is_none().then_some(name)),
            )
            .collect()
    }

    pub(crate) fn digest(&self) -> Result<ContentDigest, HostError> {
        digest(&("harw.personal-uia.retirement-inventory/v1", self))
    }

    fn require_readable(&self) -> Result<(), HostError> {
        let unreadable = self.unreadable();
        if unreadable.is_empty() {
            return Ok(());
        }
        Err(HostError::Denied(format!(
            "Nicht lesbar: {}. Unbekanntes gilt nicht als leer.",
            unreadable.join(", ")
        )))
    }

    fn sort(&mut self) {
        if let Source::Known { items } = &mut self.jobs {
            items.sort_by(|a, b| a.work.cmp(&b.work));
            // A decision names one ID and must select exactly one work item.
            if items.windows(2).any(|pair| pair[0].work == pair[1].work) {
                self.jobs = Source::Unknown;
            }
        }
        for area in [
            &mut self.device_grants,
            &mut self.peer_grants,
            &mut self.groups,
            &mut self.triggers,
            &mut self.outreach,
            &mut self.defense,
            &mut self.shared,
            &mut self.exports,
            &mut self.recovery,
        ] {
            if let Source::Known { items } = area {
                items.sort_by(|a, b| (a.kind, &a.id, a.revision).cmp(&(b.kind, &b.id, b.revision)));
            }
        }
    }

    /// Nothing may be left that acts on its own, except explicitly kept work.
    fn require_ended(&self, keep: &BTreeSet<String>) -> Result<(), HostError> {
        self.require_readable()?;
        let work = self.jobs.known().unwrap_or_default();
        let ended = work.iter().all(|item| keep.contains(&item.work))
            && self.areas().into_iter().all(|(name, area)| {
                area.known().unwrap_or_default().iter().all(|row| {
                    // The tombstone itself ends a release to a team.
                    name == "groups" || row.after == After::Kept || stays(name, row, keep)
                })
            });
        if ended {
            Ok(())
        } else {
            Err(HostError::Busy(
                "Es bestehen noch Freigaben, Termine oder offene Arbeit.".into(),
            ))
        }
    }
}

/// Only the schedule of kept work outlives the retirement, never a grant.
fn stays(area: &str, row: &Holding, keep: &BTreeSet<String>) -> bool {
    area == "triggers" && row.work.as_ref().is_some_and(|work| keep.contains(work))
}

/// Entscheidung über offene Arbeit.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OpenWork {
    /// Beendet die Arbeit. Bereits eingetretene Wirkungen bleiben bestehen.
    Settle,
    /// Lässt die Arbeit unverändert. Ein laufender Prozess wird nicht gestoppt.
    Keep,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetirementChoices {
    /// Applies to all open work without its own decision.
    pub(crate) open_work: Option<OpenWork>,
    pub(crate) decisions: BTreeMap<String, OpenWork>,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct Resolved {
    pub(crate) decided: BTreeMap<String, OpenWork>,
    pub(crate) undecided: Vec<String>,
}

impl RetirementChoices {
    /// A decision for one ID wins over the default. The default never settles
    /// work that this host cannot end, so such work stays undecided.
    pub(crate) fn resolve(&self, inventory: &RetirementInventory) -> Result<Resolved, HostError> {
        let mut resolved = Resolved::default();
        // Unreadable work already blocks the confirmation.
        let Some(items) = inventory.jobs.known() else {
            return Ok(resolved);
        };
        if let Some(id) = self
            .decisions
            .keys()
            .find(|id| !items.iter().any(|item| item.work == **id))
        {
            return Err(HostError::Denied(format!(
                "Keine offene Arbeit mit der ID {id}."
            )));
        }
        for item in items {
            let explicit = self.decisions.get(&item.work).copied();
            if explicit == Some(OpenWork::Settle) && !item.settleable {
                return Err(HostError::Denied(format!(
                    "Die Arbeit {} kann hier nicht beendet werden. Behalte sie ausdrücklich mit --keep-work.",
                    item.work
                )));
            }
            let default = self
                .open_work
                .filter(|choice| *choice == OpenWork::Keep || item.settleable);
            match explicit.or(default) {
                Some(choice) => {
                    resolved.decided.insert(item.work.clone(), choice);
                }
                None => resolved.undecided.push(item.work.clone()),
            }
        }
        Ok(resolved)
    }
}

/// The recorded end of settled work.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    /// Ended before it started.
    Cancelled,
    /// Ended after it started. Effects that already happened are not undone.
    Stopped,
    /// It had finished first. Its own result stays valid.
    Completed,
    /// It had failed first.
    Failed,
    /// Ended. Whether its effect had already happened is not known.
    Uncertain,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettledWork {
    pub(crate) work: String,
    pub(crate) kind: WorkKind,
    pub(crate) outcome: Outcome,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReceiptRow {
    pub(crate) kind: String,
    pub(crate) id: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RetirementState {
    /// `withdrawn` still names what is about to end.
    Pending,
    Complete,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetirementReceipt {
    pub(crate) version: u8,
    pub(crate) id: ContentDigest,
    pub(crate) instance_id: String,
    pub(crate) inventory: ContentDigest,
    pub(crate) state: RetirementState,
    pub(crate) settled: Vec<SettledWork>,
    pub(crate) kept: Vec<String>,
    pub(crate) withdrawn: Vec<ReceiptRow>,
    pub(crate) retained: Vec<ReceiptRow>,
    /// Configuration revision of the retired record.
    pub(crate) revision: NonZeroU64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    Work,
    Schedules,
    Outreach,
    Teams,
    Devices,
    Verified,
}

/// The durable intent. It contains no contents, only IDs and digests.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u8,
    record: PersonalUiaRecord,
    epoch: NonZeroU64,
    identity: Option<ContentDigest>,
    member: ContentDigest,
    choices: RetirementChoices,
    decided: BTreeMap<String, OpenWork>,
    work: Vec<WorkItem>,
    tombstone: ContentDigest,
    done: Vec<Step>,
    receipt: RetirementReceipt,
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| HostError::Revoked)
}

fn invalid_confirmation() -> HostError {
    HostError::Denied(INVALID_CONFIRMATION.into())
}

fn storage() -> HostError {
    HostError::Storage("Der Beleg der Stilllegung ist nicht sicher lesbar oder speicherbar.".into())
}

pub(crate) fn actor(target: &Target) -> ApprovalActor {
    ApprovalActor::Operator {
        id: target.member().device.as_str().to_owned(),
    }
}

/// The local conditions which can change while the caller holds its guards.
pub(crate) fn still_current(target: &Target) -> bool {
    harw_home::active_profile_name(target.home()) == target.profile_name()
        && require_local_writer(target).is_ok()
}

fn member_binding(target: &Target) -> Result<ContentDigest, HostError> {
    let member = target.member();
    digest(&(
        "harw.personal-uia.retirement-member/v1",
        &member.user_id,
        &member.tenant,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
    ))
}

fn token(
    target: &Target,
    record: &PersonalUiaRecord,
    inventory: ContentDigest,
    decided: &BTreeMap<String, OpenWork>,
    epoch: NonZeroU64,
    identity: Option<ContentDigest>,
) -> Result<ContentDigest, HostError> {
    let review = ("retire", LifecycleChange::Retire, inventory, decided);
    confirmation(target, record, review, epoch, identity)
}

/// The caller holds the membership, the catalog and the coordinator epoch.
/// `transcript` is computed before, because it can take long.
pub(super) fn inventory(
    target: &Target,
    record: &PersonalUiaRecord,
    transcript: &Result<ContentDigest, HostError>,
) -> RetirementInventory {
    let notebook = Parts::from(target.notebook_holdings(record));
    let cycles = Parts::from(work::cycles(target, record));
    let teams = Parts::from(team::holdings(target, record));
    let peers = Parts::from(peer_holdings(target, record));
    let mut inventory = RetirementInventory {
        jobs: Source::join([
            cycles.work,
            work::sessions(target, record).ok(),
            notebook.work,
            teams.work,
            peers.work,
        ]),
        device_grants: Source::join([device_grants(target).ok(), notebook.access]),
        peer_grants: Source::join([teams.holdings, peers.holdings]),
        groups: Source::join([team::groups(target, record).ok()]),
        triggers: Source::join([cycles.holdings, notebook.holdings]),
        outreach: Source::join([target.outreach_holdings(record).ok()]),
        defense: Source::join([defense(target, record).ok()]),
        shared: Source::join([shared(target, record).ok()]),
        exports: Source::join([exports(target).ok()]),
        recovery: Source::join([recovery(target, record, transcript).ok()]),
    };
    inventory.sort();
    inventory
}

fn device_grants(target: &Target) -> Result<Vec<Holding>, HostError> {
    Ok(target
        .device_grants()?
        .into_iter()
        .filter(|(_, grant)| !grant.revoked)
        .map(|(device, grant)| Holding {
            revision: Some(grant.revision.get()),
            term: Some(GrantTerm::new(Some(grant.expires_at))),
            ..Holding::ends("device_grant", device.as_str())
        })
        .collect())
}

#[cfg(feature = "onion-internal-probe")]
fn peer_holdings(target: &Target, record: &PersonalUiaRecord) -> Result<Found, HostError> {
    target.peer_holdings(record)
}

/// This build cannot read the peer ledger of another build.
#[cfg(not(feature = "onion-internal-probe"))]
fn peer_holdings(target: &Target, _record: &PersonalUiaRecord) -> Result<Found, HostError> {
    let present = work::names(target.remote_dir())?.iter().any(|name| {
        matches!(
            name.as_str(),
            "personal-uia-peer-v1" | "personal-uia-peer-checkpoints-v1"
        )
    });
    if present {
        return Err(HostError::Revoked);
    }
    Ok(Found::default())
}

/// A right that ends with the assistant, listed also after its own end.
fn right(kind: &'static str, id: String, revision: u64, end: Timestamp) -> Holding {
    Holding {
        revision: Some(revision),
        term: Some(GrantTerm::new(Some(end))),
        ..Holding::ends(kind, id)
    }
}

/// Assignments of exactly this assistant and their device releases. All
/// assistants of the profile share the directory. One unreadable file makes
/// the area unknown.
fn defense(target: &Target, record: &PersonalUiaRecord) -> Result<Vec<Holding>, HostError> {
    let names = work::names(target.remote_dir())?;
    Ok(personal_uia_defense::ending::held(target, record, &names)?
        .into_iter()
        .map(|row| right(row.kind, row.id, row.revision, row.expires_at))
        .collect())
}

/// Rights on the memory of this assistant and its own rights on the owner's
/// shared spaces, without names or contents. The records stay.
fn shared(target: &Target, record: &PersonalUiaRecord) -> Result<Vec<Holding>, HostError> {
    let names = work::names(&target.instance_dir())?;
    Ok(personal_uia_memory::ending::held(target, record, &names)?
        .into_iter()
        .map(|row| right(row.kind, row.id, row.revision, row.expires_at))
        .collect())
}

/// Presence of retained stores. Their contents are not opened.
fn exports(target: &Target) -> Result<Vec<Holding>, HostError> {
    let instance_dir = target.instance_dir();
    // The first assistant shares its directory with the profile's catalog.
    let legacy = instance_dir == target.remote_dir().join(STORE);
    let mut kinds = BTreeSet::new();
    let mut other = 0_usize;
    for name in work::names(&instance_dir)? {
        if name.starts_with('.')
            || matches!(name.as_str(), "grants" | JOURNAL | PROJECT_PARTS)
            || (legacy && matches!(name.as_str(), "catalog" | "instances"))
        {
            continue;
        }
        kinds.insert(match name.as_str() {
            "transcripts" => "transcripts",
            "conversation-checkpoint-v1.sealed" => "conversation_checkpoint",
            "personal-notebook.v1" => "notebook",
            "diagnosis-requester.json" => "diagnosis_permission",
            "notebook-runtime" => "notebook_receipts",
            "memory-disclosures" => "memory_disclosures",
            "requested-reminders-v1.sealed" => "reminder_inbox",
            "outreach-v1.sealed" => "outreach_receipts",
            "approvals" => "approvals",
            "jobs" => "reflection_receipts",
            "assistant-triggers" => "trigger_receipts",
            "work-origins" => "work_receipts",
            "work-requests" => "work_request_receipts",
            "approval-answers" => "approval_receipts",
            "security-notices-v1.sealed" => "security_notice_receipts",
            "assistant-policy-budget-v1.sealed" => "policy_budget",
            "assistant-policy-access-v1.sealed" => "policy_devices",
            "chat-settings-v1.sealed" => "chat_settings",
            "threads-v1.sealed" => "conversation_threads",
            "thread-checkpoints-v1.sealed" => "thread_checkpoints",
            "chat-attachments-v1" => "chat_attachments",
            "personal-reflection-v1.sealed" => "look_back",
            "chat-tools-used-v1.sealed" => "chat_tools_used",
            "chat-confirmations-v1.sealed" => "chat_confirmations",
            "turn-metrics-v1.sealed" => "turn_metrics",
            "intents-v1.sealed" => "intent_proposals",
            "wake-decisions-v1.sealed" => "wake_decisions",
            name if name.starts_with("persona-") => "persona",
            name if name.starts_with("memory-spaces-") => "memory_spaces",
            _ => {
                other += 1;
                continue;
            }
        });
    }
    let mut rows: Vec<_> = kinds
        .into_iter()
        .map(|kind| Holding::kept(kind, kind))
        .collect();
    if other > 0 {
        rows.push(Holding::kept("other", other.to_string()));
    }
    rows.extend(kept_projects(&instance_dir)?);
    Ok(rows)
}

/// The number of isolated projects whose memory or conversations stay, None if
/// there is none.
pub(super) fn kept_projects(instance_dir: &Path) -> Result<Option<Holding>, HostError> {
    let instance = match open_dir_nofollow(instance_dir) {
        Ok(directory) => File::from(directory),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let count = project_memories(&instance)?;
    Ok((count > 0).then(|| Holding::kept("project_memories", count.to_string())))
}

fn recovery(
    target: &Target,
    record: &PersonalUiaRecord,
    transcript: &Result<ContentDigest, HostError>,
) -> Result<Vec<Holding>, HostError> {
    let transcript = transcript.clone()?;
    // A damaged journal would refuse the confirmation. Show that already here.
    Journal::load(target)?;
    let mut rows = vec![
        Holding::kept("canonical_session", record.canonical_session.as_str()),
        Holding::kept("transcript_checkpoint", transcript.to_string()),
    ];
    if let Some(host) = record.lifecycle.host {
        rows.push(Holding::kept("host", host.to_string()));
    }
    if let Some(epoch) = record.lifecycle.minimum_epoch {
        rows.push(Holding {
            revision: Some(epoch.get()),
            ..Holding::kept("minimum_epoch", "coordinator")
        });
    }
    Ok(rows)
}

impl Journal {
    fn load(target: &Target) -> Result<Option<Self>, HostError> {
        let directory = open_private(&target.instance_dir())?;
        Self::read(&directory, &target.record().instance)
    }

    fn read(directory: &File, instance: &AssistantInstanceKey) -> Result<Option<Self>, HostError> {
        let path = Path::new(JOURNAL);
        let file = match open_beneath(directory.as_fd(), path, OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure_private_regular(&file)?;
        let mut bytes = Vec::new();
        (&file).take(MAX_JOURNAL + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_JOURNAL
            || file.metadata()?.nlink() != 1
            || !same_file_at(directory.as_fd(), path, &file)?
        {
            return Err(storage());
        }
        let journal: Self = serde_json::from_slice(&bytes).map_err(|_| storage())?;
        if journal.version != 1 || journal.record.instance != *instance {
            return Err(storage());
        }
        Ok(Some(journal))
    }

    fn save(&self, target: &Target) -> Result<(), HostError> {
        self.write(&open_private(&target.instance_dir())?)
    }

    fn write(&self, directory: &File) -> Result<(), HostError> {
        let bytes = serde_json::to_vec(self).map_err(|_| storage())?;
        if bytes.len() as u64 > MAX_JOURNAL {
            return Err(storage());
        }
        match write_atomic_at_with_outcome(
            directory.as_fd(),
            OsStr::new(JOURNAL),
            &bytes,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(storage()),
        }
    }

    /// Build the intent of a freshly confirmed review. Nothing is written yet.
    fn begin(
        record: &PersonalUiaRecord,
        member: ContentDigest,
        epoch: NonZeroU64,
        identity: Option<ContentDigest>,
        reviewed: (ContentDigest, &RetirementChoices),
        inventory: &RetirementInventory,
    ) -> Result<Self, HostError> {
        let (expected, choices) = reviewed;
        // This also refuses every record that is not paused.
        let next = record.lifecycle_successor(LifecycleChange::Retire, epoch, identity)?;
        inventory.require_readable()?;
        if inventory.digest()? != expected {
            return Err(invalid_confirmation());
        }
        let Resolved { decided, undecided } = choices.resolve(inventory)?;
        if !undecided.is_empty() {
            return Err(HostError::Denied(
                "Für offene Arbeit fehlt noch eine Entscheidung.".into(),
            ));
        }
        let kept = decided
            .iter()
            .filter(|(_, choice)| **choice == OpenWork::Keep)
            .map(|(work, _)| work.clone())
            .collect();
        Ok(Self {
            version: 1,
            record: record.clone(),
            epoch,
            identity,
            member,
            choices: choices.clone(),
            decided,
            work: inventory.jobs.known().unwrap_or_default().to_vec(),
            tombstone: digest(&next)?,
            done: Vec::new(),
            receipt: RetirementReceipt {
                version: 1,
                id: digest(&(
                    "harw.personal-uia.retirement-receipt/v1",
                    digest(record)?,
                    expected,
                    choices,
                ))?,
                instance_id: record.instance.instance_id.as_str().to_owned(),
                inventory: expected,
                state: RetirementState::Pending,
                settled: Vec::new(),
                kept,
                withdrawn: Vec::new(),
                retained: Vec::new(),
                revision: next.config_revision,
            },
        })
    }

    fn token(&self, target: &Target) -> Result<ContentDigest, HostError> {
        token(
            target,
            &self.record,
            self.receipt.inventory,
            &self.decided,
            self.epoch,
            self.identity,
        )
    }

    /// The same owner device on the same host continues over the reviewed
    /// record or over its exact tombstone. Every other record voids this
    /// journal and needs a new review.
    fn require_current(
        &self,
        record: &PersonalUiaRecord,
        member: ContentDigest,
        epoch: NonZeroU64,
        identity: Option<ContentDigest>,
    ) -> Result<(), HostError> {
        let current = match record.lifecycle.state {
            PersonalUiaState::Paused => *record == self.record,
            PersonalUiaState::Retired => digest(record)? == self.tombstone,
            _ => false,
        };
        if !current {
            return Err(invalid_confirmation());
        }
        if self.member != member || self.identity != identity || epoch < self.epoch {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn keep(&self) -> BTreeSet<String> {
        self.receipt.kept.iter().cloned().collect()
    }

    /// Name what the next steps end, before the first of them runs. A resumed
    /// run adds what has appeared since.
    fn plan(&mut self, inventory: &RetirementInventory) -> Result<(), HostError> {
        inventory.require_readable()?;
        let undecided = inventory
            .jobs
            .known()
            .unwrap_or_default()
            .iter()
            .any(|item| !self.decided.contains_key(&item.work));
        if undecided {
            return Err(HostError::Denied(NEW_WORK.into()));
        }
        let keep = self.keep();
        for (name, area) in inventory.areas() {
            for row in area.known().unwrap_or_default() {
                let rows = if row.after == After::Kept || stays(name, row, &keep) {
                    &mut self.receipt.retained
                } else {
                    &mut self.receipt.withdrawn
                };
                if !rows
                    .iter()
                    .any(|old| old.kind == row.kind && old.id == row.id)
                {
                    rows.push(ReceiptRow {
                        kind: row.kind.to_owned(),
                        id: row.id.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self, target: &Target, step: Step) -> Result<(), HostError> {
        if !self.done.contains(&step) {
            self.done.push(step);
        }
        self.save(target)
    }

    fn record_outcome(&mut self, item: &WorkItem, outcome: Outcome) {
        self.receipt.settled.push(SettledWork {
            work: item.work.clone(),
            kind: item.kind,
            outcome,
        });
    }

    /// End everything up to the tombstone. The caller holds the exact paused
    /// record. Each step can be repeated after an interruption.
    fn advance(
        &mut self,
        target: &Target,
        catalog: &PersonalUiaCatalog,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
        transcript: &Result<ContentDigest, HostError>,
    ) -> Result<(), HostError> {
        self.plan(&inventory(target, record, transcript))?;
        self.save(target)?;
        let keep = self.keep();
        let settle: Vec<_> = self
            .work
            .iter()
            .filter(|item| {
                self.decided.get(&item.work) == Some(&OpenWork::Settle)
                    && !self.receipt.settled.iter().any(|row| row.work == item.work)
            })
            .cloned()
            .collect();
        for item in settle.iter().filter(|item| item.kind != WorkKind::Notebook) {
            let outcome = settle_work(target, record, epoch, item)?;
            self.record_outcome(item, outcome);
            self.save(target)?;
        }
        self.finish(target, Step::Work)?;

        // The triggers of settled cycles were fenced together with their jobs.
        target.retire_notebook(catalog, record, epoch, &keep)?;
        for item in settle.iter().filter(|item| item.kind == WorkKind::Notebook) {
            self.record_outcome(item, Outcome::Uncertain);
        }
        self.finish(target, Step::Schedules)?;

        target.stop_outreach(record)?;
        self.finish(target, Step::Outreach)?;

        team::withdraw(target, record)?;
        withdraw_peers(target, record, epoch)?;
        self.finish(target, Step::Teams)?;

        let names = work::names(target.remote_dir())?;
        personal_uia_defense::ending::take_back(target, record, &names)?;
        personal_uia_memory::ending::take_back(target, record)?;
        target.withdraw_device_grants()?;
        self.finish(target, Step::Devices)?;

        inventory(target, record, transcript).require_ended(&keep)?;
        self.finish(target, Step::Verified)
    }

    fn complete(&mut self, target: &Target) -> Result<(), HostError> {
        if self.receipt.state != RetirementState::Complete {
            self.receipt.state = RetirementState::Complete;
            self.save(target)?;
        }
        Ok(())
    }
}

fn settle_work(
    target: &Target,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
    item: &WorkItem,
) -> Result<Outcome, HostError> {
    match item.kind {
        WorkKind::Cycle => work::settle_cycle(target, record, &item.work),
        WorkKind::WorkDriver => work::settle_driver(target, record, &item.work),
        WorkKind::Reflection => work::settle_reflection(target, &item.work),
        WorkKind::Team => team::settle(target, record, &item.work),
        WorkKind::Peer => settle_peer(target, record, epoch, &item.work),
        // The calendar ends its reservations together with their schedules.
        WorkKind::Notebook => Err(HostError::Revoked),
    }
}

#[cfg(feature = "onion-internal-probe")]
fn settle_peer(
    target: &Target,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
    work: &str,
) -> Result<Outcome, HostError> {
    target.settle_peer_work(record, epoch, work)
}

#[cfg(not(feature = "onion-internal-probe"))]
fn settle_peer(
    _target: &Target,
    _record: &PersonalUiaRecord,
    _epoch: NonZeroU64,
    _work: &str,
) -> Result<Outcome, HostError> {
    Err(HostError::Revoked)
}

#[cfg(feature = "onion-internal-probe")]
fn withdraw_peers(
    target: &Target,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
) -> Result<(), HostError> {
    target.withdraw_peer_grants(record, epoch)
}

#[cfg(not(feature = "onion-internal-probe"))]
fn withdraw_peers(
    target: &Target,
    record: &PersonalUiaRecord,
    _epoch: NonZeroU64,
) -> Result<(), HostError> {
    peer_holdings(target, record).map(|_| ())
}

pub(super) fn pin(target: &Target) -> Result<Option<ContentDigest>, HostError> {
    if target.record().lifecycle.host.is_none() {
        return Ok(None);
    }
    receiver(target.home(), false)?
        .map(Some)
        .ok_or_else(|| HostError::Denied(RECEIVER_REQUIRED.into()))
}

/// End every right and all open work that a restored state brings along. The
/// caller holds the guards and the exact paused record. Nothing is sent, run
/// or requeued, and every step can be repeated after an interruption.
///
/// These are the steps of [`Journal::advance`] without a journal and without a
/// tombstone. They are repeated here so that its saves stay exactly as they
/// are.
///
/// # Errors
/// An unreadable area, and anything that would still act afterwards.
pub(super) fn deactivate(
    target: &Target,
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
    transcript: &Result<ContentDigest, HostError>,
) -> Result<Vec<Value>, HostError> {
    let before = inventory(target, record, transcript);
    before.require_readable()?;
    let work = before.jobs.known().unwrap_or_default();
    // A job that this host does not have cannot be ended here.
    let keep: BTreeSet<_> = work
        .iter()
        .filter(|item| !item.settleable)
        .map(|item| item.work.clone())
        .collect();
    let mut rows = Vec::new();
    for item in work {
        let outcome = if !item.settleable {
            None
        } else if item.kind == WorkKind::Notebook {
            Some(Outcome::Uncertain)
        } else {
            Some(settle_work(target, record, epoch, item)?)
        };
        rows.push(json!({
            "work": item.work,
            "kind": item.kind,
            "outcome": restored_outcome(item, outcome),
        }));
    }
    target.retire_notebook(catalog, record, epoch, &keep)?;
    target.stop_outreach(record)?;
    team::withdraw(target, record)?;
    withdraw_peers(target, record, epoch)?;
    let names = work::names(target.remote_dir())?;
    personal_uia_defense::ending::take_back(target, record, &names)?;
    personal_uia_memory::ending::take_back(target, record)?;
    target.withdraw_device_grants()?;
    inventory(target, record, transcript).require_ended(&keep)?;
    Ok(rows)
}

/// Work that had started is never reported as cancelled, because its effect
/// may already have happened.
fn restored_outcome(item: &WorkItem, outcome: Option<Outcome>) -> &'static str {
    match outcome {
        Some(Outcome::Completed) => "completed",
        Some(Outcome::Failed) => "failed",
        Some(Outcome::Cancelled) if item.attempt == 0 && item.state != OpenWorkState::Uncertain => {
            "cancelled"
        }
        _ => "outcome_unknown",
    }
}

/// The guards of every lifecycle change, in their normal order.
pub(super) fn guarded<T>(
    target: &Target,
    epoch: NonZeroU64,
    identity: Option<ContentDigest>,
    operation: impl FnOnce(&PersonalUiaCatalog, &PersonalUiaRecord) -> Result<T, HostError>,
) -> Result<T, HostError> {
    target.with_current_catalog(|catalog, record| {
        if active_device(target.remote_dir(), target.member())?.tier != PermissionTier::Owner
            || pin(target)? != identity
        {
            return Err(HostError::Revoked);
        }
        require_local_writer(target)?;
        RecordStore::new(&target.remote_dir().join("host"))
            .with_stable_epoch(epoch.get(), || operation(catalog, record))
            .ok_or(HostError::Revoked)?
    })
}

/// Preview a retirement, or carry out exactly the confirmed one.
pub(super) fn run(
    target: &Target,
    choices: &RetirementChoices,
    confirm: Option<&str>,
    epoch: NonZeroU64,
    identity: Option<ContentDigest>,
) -> Result<Value, HostError> {
    let transcript = checkpoint(target);
    let (mut value, confirmed) = guarded(target, epoch, identity, |catalog, record| {
        let mut value = stored(record, epoch, &catalog.work_intake(record));
        value["change"] = json!(LifecycleChange::Retire);
        if let Some(journal) = interrupted(target, confirm)? {
            if journal.choices != *choices {
                return Err(HostError::Denied(
                    "Wiederhole die Stilllegung mit denselben Angaben zur offenen Arbeit.".into(),
                ));
            }
            journal.require_current(record, member_binding(target)?, epoch, identity)?;
            return Ok((value, Some(journal.receipt.inventory)));
        }
        let next = record.lifecycle_successor(LifecycleChange::Retire, epoch, identity)?;
        let inventory = inventory(target, record, &transcript);
        let inventory_digest = inventory.digest()?;
        let Resolved { decided, undecided } = choices.resolve(&inventory)?;
        let unreadable = inventory.unreadable();
        let ready = unreadable.is_empty() && undecided.is_empty();
        let exact = token(target, record, inventory_digest, &decided, epoch, identity)?;
        if let Some(given) = confirm {
            if !ready || given != exact.to_string() {
                return Err(invalid_confirmation());
            }
            return Ok((value, Some(inventory_digest)));
        }
        value["next_revision"] = json!(next.config_revision);
        value["next_lifecycle"] = json!(next.lifecycle.state);
        value["state"] = json!("preview");
        value["open_work"] = open_work(&inventory, &decided);
        value["inventory"] = json!(inventory);
        value["unreadable"] = json!(unreadable);
        value["ready"] = json!(ready);
        if ready {
            value["confirmation"] = json!(exact);
        }
        Ok((value, None))
    })?;
    if let Some(inventory) = confirmed {
        let receipt = apply_retirement(target, inventory, choices)?;
        value["state"] = json!("applied");
        value["next_revision"] = json!(receipt.revision);
        value["next_lifecycle"] = json!(PersonalUiaState::Retired);
        value["revision"] = json!(receipt.revision);
        value["lifecycle"] = json!(PersonalUiaState::Retired);
        value["receipt"] = json!(receipt);
    }
    Ok(value)
}

/// The journal of the run that this confirmation has already started.
fn interrupted(target: &Target, confirm: Option<&str>) -> Result<Option<Journal>, HostError> {
    let Some(given) = confirm else {
        return Ok(None);
    };
    let Some(journal) = Journal::load(target)? else {
        return Ok(None);
    };
    Ok((journal.token(target)?.to_string() == given).then_some(journal))
}

/// One row for each open work item. An unreadable list stays null.
fn open_work(inventory: &RetirementInventory, decided: &BTreeMap<String, OpenWork>) -> Value {
    json!(inventory.jobs.known().map(|items| {
        items
            .iter()
            .map(|item| {
                let decision = match decided.get(&item.work) {
                    Some(OpenWork::Settle) => "settle",
                    Some(OpenWork::Keep) => "keep",
                    None => "undecided",
                };
                json!({"work": item.work, "decision": decision})
            })
            .collect::<Vec<_>>()
    }))
}

/// The current inventory for a review. Nothing is written. The caller holds
/// the guards of its visit.
pub(crate) fn read_inventory(target: &Target) -> RetirementInventory {
    inventory(target, target.record(), &checkpoint(target))
}

/// Whether exactly this confirmed retirement has already started.
pub(crate) fn begun(
    target: &Target,
    expected: ContentDigest,
    choices: &RetirementChoices,
) -> Result<bool, HostError> {
    let Some(journal) = Journal::load(target)?
        .filter(|journal| journal.receipt.inventory == expected && journal.choices == *choices)
    else {
        return Ok(false);
    };
    let epoch = RecordStore::new(&target.remote_dir().join("host")).durable_epoch()?;
    Ok(journal
        .require_current(
            target.record(),
            member_binding(target)?,
            epoch,
            pin(target)?,
        )
        .is_ok())
}

/// End what the reviewed inventory lists and publish the tombstone. The caller
/// holds no guard and has confirmed exactly this inventory and these choices.
///
/// An interrupted run is continued by the same call. Only a complete receipt
/// is ever returned.
pub(crate) fn apply_retirement(
    target: &Target,
    inventory_digest: ContentDigest,
    choices: &RetirementChoices,
) -> Result<RetirementReceipt, HostError> {
    let transcript = checkpoint(target);
    let epoch = RecordStore::new(&target.remote_dir().join("host")).durable_epoch()?;
    let identity = pin(target)?;
    guarded(target, epoch, identity, |catalog, record| {
        let retired = matches!(record.lifecycle.state, PersonalUiaState::Retired);
        let member = member_binding(target)?;
        // A journal that no longer fits is replaced. That needs the inventory
        // to be exactly the reviewed one, and a retired record refuses it.
        let earlier = Journal::load(target)?.filter(|journal| {
            journal.receipt.inventory == inventory_digest
                && journal.choices == *choices
                && journal
                    .require_current(record, member, epoch, identity)
                    .is_ok()
        });
        let mut journal = match earlier {
            Some(journal) => journal,
            None => Journal::begin(
                record,
                member,
                epoch,
                identity,
                (inventory_digest, choices),
                &inventory(target, record, &transcript),
            )?,
        };
        if !retired {
            let steps = catalog.with_exact_records(&[record], || {
                journal.advance(target, catalog, record, epoch, &transcript)
            });
            // The tombstone takes the exclusive catalog lock on its own.
            steps
                .and_then(|()| {
                    catalog.change_lifecycle(record, LifecycleChange::Retire, epoch, identity)
                })
                .map_err(unfinished)?;
        }
        journal.complete(target).map_err(unfinished)?;
        Ok(journal.receipt)
    })
}

fn unfinished(cause: HostError) -> HostError {
    // The same confirmation can never cover work that nobody decided about.
    if matches!(&cause, HostError::Denied(reason) if reason == NEW_WORK) {
        return HostError::Denied(format!(
            "Die Stilllegung ist noch nicht abgeschlossen. {NEW_WORK}"
        ));
    }
    HostError::Storage(format!(
        "Die Stilllegung ist noch nicht abgeschlossen. Wiederhole denselben Befehl mit derselben Bestätigung. Ursache: {cause}"
    ))
}

#[cfg(test)]
pub(super) mod tests;
