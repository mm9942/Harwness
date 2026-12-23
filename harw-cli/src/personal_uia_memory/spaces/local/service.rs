//! Typed local and private conversations of this device for an interactive
//! view. It prints nothing and has no rule of its own: each call goes through
//! the same admission, review and store as the native commands.
//!
//! Every call blocks and may start a runtime of its own, also for minutes.
//! Never make one on a thread that drives a runtime. Nothing here has a
//! `Debug` form if it can hold private text or a private name, and an error
//! names a kind only.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    os::fd::AsFd as _,
    path::PathBuf,
    sync::Arc,
};

use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath, read_dir_names};
use harw_memory::routing::federation::MAX_SELECTION;
use harw_runtime::model::PersonalWorkAdmission;
use jiff::SignedDuration;

use super::super::super::{
    MAX_STDIN_BYTES, installed_profile_base, read_fact_body, valid_fact_body,
};
use super::*;
use inference::{Ask, MAX_TURNS, Prepared, Refusal, Reply, Request, Resolved};
use mutations::{check_text, conflict};
use profile::Conversation;
use settings::{TranscriptMode, TranscriptPolicy};
use temporary::{Engine, Refused, Temporary};

const LOCAL_GGUF: &str = "local-gguf";
const MODEL_DIR: &str = "uia-offline-models";
const MODEL_BYTES: std::ops::RangeInclusive<u64> = 4..=64 * 1024 * 1024 * 1024;
const MAX_MODELS: usize = 512;
/// How long the owner can look at a review before it is void.
const REVIEW: SignedDuration = SignedDuration::from_mins(5);
const SAVING: SignedDuration = SignedDuration::from_hours(1);
const READING: SignedDuration = SignedDuration::from_hours(24);

/// Private text or a private name. Dropping it overwrites it.
pub(crate) type Private = Zeroizing<String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalMode {
    /// Stored on this device. A chosen API model may process a question.
    Local,
    /// Stored on this device and processed only inside this program.
    Private,
    /// Never stored. It ends with the opened service.
    Temporary,
}

impl LocalMode {
    fn storage(self) -> Mode {
        match self {
            Self::Local | Self::Temporary => Mode::Local,
            Self::Private => Mode::Private,
        }
    }
}

/// Why something is not possible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalError {
    /// Neither an installed assistant nor a verified selection exists here.
    NoAssistant,
    /// An installed assistant needs the exact ID of an enrolled Owner device.
    DeviceRequired,
    /// Several are known. One of [`assistants`] must be named.
    AssistantRequired,
    NoModel,
    /// This build cannot run a model inside the program.
    Unsupported,
    Unavailable,
    /// The state is not the reviewed or shown one any more.
    Changed,
    Refused,
    /// The earlier question cannot be continued.
    Continuation,
    /// A record or the text of a turn cannot be read, for example because its
    /// release ended.
    Unreadable,
    TooLong,
    Full,
    Expired,
    /// The temporary conversation is over and forgotten.
    Ended,
}

impl From<&HostError> for LocalError {
    fn from(error: &HostError) -> Self {
        match error {
            HostError::Revoked => Self::Changed,
            HostError::Denied(text) if text == INVALID_CONFIRMATION => Self::Changed,
            HostError::Denied(_) => Self::Refused,
            HostError::Busy(_) if error.to_string() == conflict().to_string() => Self::Changed,
            _ => Self::Unavailable,
        }
    }
}

impl LocalError {
    /// The store does not tell why text is withheld.
    fn withheld(self) -> Self {
        match self {
            Self::Refused | Self::Changed => Self::Unreadable,
            other => other,
        }
    }
}

/// Where a question is processed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LocalPlace {
    /// Inside this program, without any connection.
    InProcess,
    /// At a service with this origin. One on this device counts as well,
    /// because it is another program.
    Api { endpoint: String },
}

/// One model. Choosing an [`LocalPlace::Api`] is what permits that service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalModel {
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) place: LocalPlace,
}

pub(crate) enum LocalApiModels {
    /// Private conversations offer nothing with a connection. No provider was
    /// looked up for this list.
    NotOffered,
    /// The configuration cannot be read. That is not an empty list.
    Unreadable,
    Listed(Vec<LocalModel>),
}

pub(crate) struct LocalModels {
    /// Model files of this device. They are checked only when one is chosen.
    pub(crate) embedded: Vec<LocalModel>,
    /// Whether this build can run them.
    pub(crate) embedded_supported: bool,
    pub(crate) api: LocalApiModels,
}

impl LocalModels {
    /// Everything that a question can really choose.
    pub(crate) fn usable(self) -> Result<Vec<LocalModel>, LocalError> {
        let mut models = self.embedded;
        if !self.embedded_supported {
            models.clear();
        }
        let mut unreadable = false;
        match self.api {
            LocalApiModels::NotOffered => {}
            LocalApiModels::Unreadable => unreadable = true,
            LocalApiModels::Listed(rows) => models.extend(rows),
        }
        match models.is_empty() {
            true if unreadable => Err(LocalError::Unavailable),
            true => Err(LocalError::NoModel),
            false => Ok(models),
        }
    }
}

/// How this device knows the assistant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalDefinition {
    /// Installed here and checked just now.
    Installed,
    /// Hosted elsewhere. The time is that of the last successful check.
    LastVerified(Timestamp),
}

/// One assistant that [`LocalConversations::open`] can be given.
pub(crate) struct LocalAssistant {
    /// Exact value for `assistant`.
    pub(crate) choice: String,
    pub(crate) instance: String,
    /// `None` if only its own store knows it.
    pub(crate) display_name: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) host: String,
    pub(crate) definition: LocalDefinition,
}

/// How long stored questions and answers stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalTranscript {
    Keep,
    Days(u16),
    Off,
}

impl LocalTranscript {
    fn of(policy: TranscriptPolicy) -> Result<Self, HostError> {
        Ok(match policy.mode {
            TranscriptMode::Keep => Self::Keep,
            TranscriptMode::Days => Self::Days(policy.days.ok_or_else(unavailable)?),
            TranscriptMode::Off => Self::Off,
        })
    }
}

pub(crate) struct LocalSummary {
    /// Node that hosts the assistant.
    pub(crate) host: String,
    pub(crate) assistant: String,
    pub(crate) definition: LocalDefinition,
    /// Available spaces that questions may read from.
    pub(crate) reads: Vec<Private>,
    /// Space that receives new memories.
    pub(crate) writes: Option<Private>,
    pub(crate) transcript: LocalTranscript,
}

pub(crate) struct LocalThread {
    pub(crate) name: Private,
    pub(crate) turns: u32,
    pub(crate) last: Option<Timestamp>,
}

/// One stored question without its text.
pub(crate) struct LocalTurnRow {
    pub(crate) id: String,
    pub(crate) requested: Timestamp,
    /// `false` if no confirmed answer exists. The question may still have
    /// been sent.
    pub(crate) answered: bool,
    pub(crate) processor: LocalModel,
    pub(crate) previous: Option<String>,
}

pub(crate) struct LocalTurn {
    pub(crate) id: String,
    pub(crate) question: Private,
    pub(crate) answer: Private,
    pub(crate) records: Vec<LocalRecordUse>,
    /// Names of the remote sources of a question from the command line.
    pub(crate) remote: Vec<String>,
}

pub(crate) struct LocalSpace {
    pub(crate) name: Private,
    pub(crate) online: bool,
    pub(crate) read_only: bool,
    pub(crate) reads: bool,
    pub(crate) writes: bool,
    /// `None` for a mounted source, which keeps its own records.
    pub(crate) records: Option<u32>,
}

/// Whether this device may read a record now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalAccess {
    Until(Timestamp),
    Closed,
}

pub(crate) struct LocalRecordRow {
    pub(crate) fact: Private,
    pub(crate) revision: NonZeroU64,
    pub(crate) updated: Timestamp,
    pub(crate) access: LocalAccess,
}

pub(crate) struct LocalRecord {
    pub(crate) space: Private,
    pub(crate) fact: Private,
    pub(crate) revision: NonZeroU64,
    pub(crate) updated: Timestamp,
    pub(crate) text: Private,
}

/// One exact version of a record that a question uses.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LocalRecordUse {
    pub(crate) space: Private,
    pub(crate) fact: Private,
    pub(crate) revision: NonZeroU64,
}

pub(crate) enum LocalChange {
    CreateSpace {
        space: Private,
    },
    /// `expected` is the version that was shown. `None` stands for a new
    /// name, and one that is in use is refused.
    Save {
        space: Private,
        fact: Private,
        expected: Option<NonZeroU64>,
        text: Private,
    },
    /// Let this device read one record for a limited time.
    Release {
        space: Private,
        fact: Private,
    },
    Forget {
        space: Private,
        fact: Private,
        expected: NonZeroU64,
    },
}

/// Something that the confirmation also changes, next to the change itself.
pub(crate) enum LocalEffect {
    /// Questions may read from this space.
    Reads { space: Private },
    /// New memories go to this space, instead of the replaced one.
    WritesTo {
        space: Private,
        replaces: Option<Private>,
    },
    /// This device may save in the space until then.
    MaySave { space: Private, until: Timestamp },
    /// This device may read the record until then.
    MayRead {
        space: Private,
        fact: Private,
        until: Timestamp,
    },
    /// The permission to read the changed record ends.
    ReadEnds,
    /// Number of other records that depend on it and go away.
    RemovesRecords(u32),
    /// Number of stored questions that used it and go away.
    RemovesTurns(u32),
}

/// The review of one change, with everything that applying it needs. One use,
/// therefore not `Clone`.
pub(crate) struct LocalChangeReview {
    pub(crate) id: String,
    pub(crate) confirmation: String,
    /// Complete. The owner approves exactly what is listed here.
    pub(crate) effects: Vec<LocalEffect>,
    pub(crate) expires_at: Timestamp,
    steps: Vec<SpaceArgs>,
    /// Belongs to the last step.
    body: Option<Private>,
    /// Token of the first step. Each later one exists only after the one
    /// before it.
    first: String,
    /// Revision of the store that the review saw.
    base: u64,
}

/// Outcome of a confirmed change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalApplied {
    Done,
    /// Certainly nothing was changed.
    Refused(LocalError),
    /// Some of the listed effects are in place, the change itself is not.
    Partly(LocalError),
    /// May have been changed. Never repeat.
    Unknown,
}

pub(crate) struct LocalQuestion {
    /// `None` exactly in a temporary conversation.
    pub(crate) thread: Option<Private>,
    pub(crate) text: Private,
    pub(crate) records: Vec<LocalRecordUse>,
    /// The one stored question that goes along.
    pub(crate) previous: Option<String>,
    pub(crate) processor: LocalModel,
}

enum Prepare {
    Stored(Box<Ask>),
    /// A new conversation, or `None` to go on with the open one.
    Temporary(Option<Box<Engine>>),
}

/// Everything that one confirmation approves. One use, therefore not `Clone`.
pub(crate) struct LocalReview {
    /// ID of the question. A stored row later has the same one.
    pub(crate) turn: String,
    pub(crate) mode: LocalMode,
    pub(crate) thread: Option<Private>,
    /// Exactly the text of the question.
    pub(crate) question: Private,
    pub(crate) records: Vec<LocalRecordUse>,
    pub(crate) previous: Option<String>,
    /// Earlier exchanges of a temporary conversation that go along. The
    /// oldest ones are left out if the request would be too long, and the
    /// answer says how many.
    pub(crate) carried: u32,
    pub(crate) processor: LocalModel,
    pub(crate) expires_at: Timestamp,
    pub(crate) transcript: LocalTranscript,
    /// Whether question and answer stay on this device.
    pub(crate) stores_turn: bool,
    pub(crate) confirmation: String,
    prepared: Prepare,
}

pub(crate) struct LocalAnswer {
    pub(crate) turn: String,
    pub(crate) text: Private,
    pub(crate) stored: bool,
    /// Oldest exchanges of a temporary conversation that were dropped.
    pub(crate) forgotten: u32,
}

/// Outcome of a confirmed question.
pub(crate) enum LocalConfirmed {
    Answered(LocalAnswer),
    /// Certainly not sent.
    Refused(LocalError),
    /// Already used earlier. Nothing was sent now.
    Used {
        answered: bool,
        stored: bool,
    },
    /// May have been sent. Never repeat.
    Unknown,
}

/// The open temporary conversation. It belongs to one model.
struct Chat {
    processor: LocalModel,
    engine: Box<Engine>,
    exchanges: u32,
}

/// The local store and its models for exactly one mode and one assistant.
/// Dropping it forgets a temporary conversation.
pub(crate) struct LocalConversations {
    home: PathBuf,
    device: DeviceId,
    assistant: String,
    mode: LocalMode,
    chat: Option<Chat>,
}

// The stored reports as this service reads them. Another shape is an error.
#[derive(Deserialize)]
struct Route {
    provider: String,
    model: String,
    endpoint: String,
    api: String,
}

impl From<Route> for LocalModel {
    fn from(route: Route) -> Self {
        Self {
            provider: route.provider,
            model: route.model,
            place: if route.api == LOCAL_GGUF {
                LocalPlace::InProcess
            } else {
                LocalPlace::Api {
                    endpoint: route.endpoint,
                }
            },
        }
    }
}

#[derive(Deserialize)]
struct ThreadOf {
    thread: String,
}

#[derive(Deserialize)]
struct HistoryReport {
    turns: Vec<HistoryRow>,
}

#[derive(Deserialize)]
struct HistoryRow {
    turn: String,
    answered: bool,
    processor: Route,
    requested: Timestamp,
    previous: Option<String>,
}

#[derive(Deserialize)]
struct UsedSource {
    selector: RecordSelector,
    revision: NonZeroU64,
}

#[derive(Deserialize)]
struct RemoteName {
    alias: String,
}

fn parsed<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|_| unavailable())
}

fn field<T: serde::de::DeserializeOwned>(report: &mut Value, name: &str) -> Result<T, LocalError> {
    report
        .get_mut(name)
        .map(Value::take)
        .and_then(|value| serde_json::from_value(value).ok())
        .ok_or(LocalError::Unavailable)
}

/// Moves the text out, so that no second copy stays behind.
fn text(report: &mut Value, name: &str) -> Result<Private, LocalError> {
    match report.get_mut(name).map(Value::take) {
        Some(Value::String(text)) => Ok(Zeroizing::new(text)),
        _ => Err(LocalError::Unavailable),
    }
}

fn private(text: &str) -> Private {
    Zeroizing::new(text.to_owned())
}

fn count(number: usize) -> u32 {
    u32::try_from(number).unwrap_or(u32::MAX)
}

fn after(now: Timestamp, time: SignedDuration) -> Result<Timestamp, LocalError> {
    now.checked_add(time).map_err(|_| LocalError::Unavailable)
}

fn fresh_id(kind: &str) -> Result<String, LocalError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| LocalError::Unavailable)?;
    let id = format!("{kind}-{:032x}", u128::from_be_bytes(bytes));
    valid_fact_name(&id)
        .then_some(id)
        .ok_or(LocalError::Unavailable)
}

/// Whether the active profile lists an installed assistant. An unreadable
/// index is an error and never the device's own memory.
fn installed(home: &Path) -> Result<Vec<harw_protocol::uia::AssistantInstanceKey>, LocalError> {
    let profile = harw_home::active_profile_name(home);
    let path = harw_home::profile_dir(home, &profile)
        .map_err(|_| LocalError::Unavailable)?
        .join(STATE_DIR_NAME)
        .join("remote");
    let remote = match open_private(&path) {
        Ok(remote) => remote,
        // A device that was never set up knows nobody.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(LocalError::NoAssistant);
        }
        Err(_) => return Err(LocalError::Unavailable),
    };
    Ok(load_profile(&remote)
        .map_err(|_| LocalError::Unavailable)?
        .entries()
        .map(|(key, _)| key.clone())
        .collect())
}

fn last_verified(seconds: NonZeroU64) -> Result<LocalDefinition, HostError> {
    i64::try_from(seconds.get())
        .ok()
        .and_then(|seconds| Timestamp::from_second(seconds).ok())
        .map(LocalDefinition::LastVerified)
        .ok_or_else(unavailable)
}

/// Every assistant that this device can hold local memory for. Works without
/// a connection.
pub(crate) fn assistants(home: &Path) -> Result<Vec<LocalAssistant>, LocalError> {
    let listed = installed(home)?;
    if !listed.is_empty() {
        return Ok(listed
            .into_iter()
            .map(|key| LocalAssistant {
                choice: key.instance_id.as_str().to_owned(),
                instance: key.instance_id.as_str().to_owned(),
                display_name: None,
                description: None,
                host: key.scope.issuer.as_str().to_owned(),
                definition: LocalDefinition::Installed,
            })
            .collect());
    }
    super::device::assistants(home)
        .map_err(|_| LocalError::Unavailable)?
        .into_iter()
        .map(|row| {
            Ok(LocalAssistant {
                choice: row.reference,
                instance: row.verified.instance.instance_id.as_str().to_owned(),
                definition: last_verified(row.verified.last_verified_unix)
                    .map_err(|error| LocalError::from(&error))?,
                display_name: Some(row.verified.display_name),
                description: row.verified.description,
                host: row.verified.host.as_str().to_owned(),
            })
        })
        .collect()
}

/// Names of the model files, without opening their contents.
fn embedded_models(home: &Path) -> io::Result<Vec<LocalModel>> {
    let directory = match open_private_child(&open_private(home)?, MODEL_DIR) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let usable = |file: &str| {
        open_beneath(directory.as_fd(), Path::new(file), OpenMode::read_only()).is_ok_and(|file| {
            ensure_private_regular(&file).is_ok()
                && file
                    .metadata()
                    .is_ok_and(|meta| meta.nlink() == 1 && MODEL_BYTES.contains(&meta.len()))
        })
    };
    Ok(read_dir_names(directory.as_fd())?
        .iter()
        .filter_map(|name| name.to_str())
        .filter(|name| usable(name))
        .filter_map(|name| name.strip_suffix(".gguf"))
        .filter(|name| valid_fact_name(name))
        .take(MAX_MODELS)
        .map(|name| LocalModel {
            provider: LOCAL_GGUF.into(),
            model: name.to_owned(),
            place: LocalPlace::InProcess,
        })
        .collect())
}

/// Cataloged models of each provider that a local question may use. Reads no
/// credential and contacts nobody.
fn api_models(home: &Path) -> Option<Vec<LocalModel>> {
    let path = harw_home::profile_dir(home, &harw_home::active_profile_name(home)).ok()?;
    let config = crate::personal_uia_recall::ProcessorRoutePolicy::new(home, &path)
        .and_then(|policy| policy.load())
        .ok()?;
    let mut catalog: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (id, entry) in &config.models {
        if *id == entry.id && entry.provider != LOCAL_GGUF {
            catalog.entry(&entry.provider).or_default().insert(id);
        }
    }
    let mut models = Vec::new();
    for (provider, ids) in catalog {
        // The route is the same for all models of a provider.
        let Some(first) = ids.first() else { continue };
        let Some(LocalModel { place, .. }) =
            Resolved::select(home, Mode::Local, provider, first, true)
                .ok()
                .and_then(|route| shown(&route).ok())
        else {
            continue;
        };
        models.extend(ids.into_iter().map(|id| LocalModel {
            provider: provider.to_owned(),
            model: id.to_owned(),
            place: place.clone(),
        }));
    }
    models.truncate(MAX_MODELS);
    Some(models)
}

fn shown(route: &Resolved) -> Result<LocalModel, HostError> {
    let value = serde_json::to_value(&route.destination).map_err(|_| unavailable())?;
    parsed::<Route>(value).map(Into::into)
}

/// The steps of one change and what they do besides it.
struct Plan {
    actions: Vec<Action>,
    effects: Vec<LocalEffect>,
    body: Option<Private>,
    base: u64,
}

fn live_records(state: &State) -> usize {
    state
        .spaces
        .values()
        .flat_map(|space| space.records.values())
        .filter(|record| record.value.is_some())
        .count()
}

fn write_scope(space: &str) -> GrantScope {
    GrantScope {
        right: Right::Write,
        space: space.to_owned(),
        fact: None,
        destination: None,
    }
}

fn grant_until(scope: GrantScope, until: Timestamp) -> Action {
    Action::Grant {
        scope,
        expires_at: Some(until.to_string()),
        allow_canonical_readership: false,
        allow_background: false,
    }
}

/// Finds the ordinary commands for a change and tries them on `state`, which
/// is only a copy in memory. The store decides again at each step.
fn plan(context: &Context<'_>, mut state: State, change: LocalChange) -> Result<Plan, LocalError> {
    let host = |error: HostError| LocalError::from(&error);
    let base = state.revision;
    let slot = context.identity.slot().map_err(host)?;
    let (reads, writes, profile_revision) = state
        .profiles
        .get(&slot)
        .map_or((Vec::new(), None, 0), |row| {
            (row.read.clone(), row.write.clone(), row.revision.get())
        });
    let mut actions = Vec::new();
    let mut effects = Vec::new();
    let mut body = None;
    // The record that the last step changes.
    let mut touched = None;
    let cleaning = matches!(change, LocalChange::Forget { .. });
    match change {
        LocalChange::CreateSpace { space } => {
            if !valid_fact_name(&space) || state.spaces.contains_key(space.as_str()) {
                return Err(LocalError::Refused);
            }
            if state.spaces.len() >= model::MAX_SPACES {
                return Err(LocalError::Full);
            }
            actions.push(Action::Create {
                space: space.to_string(),
                shared: false,
            });
            let mut read = reads;
            let mut write = writes;
            if read.len() < MAX_SELECTION {
                read.push(space.to_string());
                effects.push(LocalEffect::Reads {
                    space: space.clone(),
                });
            }
            if write.is_none() {
                write = Some(space.to_string());
                effects.push(LocalEffect::WritesTo {
                    space,
                    replaces: None,
                });
            }
            if !effects.is_empty() {
                actions.push(Action::Select {
                    read,
                    write,
                    expected_revision: profile_revision,
                });
            }
        }
        LocalChange::Save {
            space,
            fact,
            expected,
            text,
        } => {
            if text.len() > MAX_STDIN_BYTES {
                return Err(LocalError::TooLong);
            }
            let provided = read_fact_body(text.as_bytes()).map_err(|_| LocalError::Refused)?;
            check_text(&provided).map_err(host)?;
            body = Some(provided);
            let selector = Selector {
                space: space.to_string(),
                fact: fact.to_string(),
            };
            let selected = selector.checked().map_err(host)?;
            let target = state.online(&space).map_err(host)?;
            if target.external.is_some() {
                return Err(LocalError::Refused);
            }
            let current = target.records.get(fact.as_str());
            let expected_revision = match (expected, current) {
                (Some(seen), Some(row)) if row.value.is_some() && row.revision == seen => {
                    seen.get()
                }
                (Some(_), _) => return Err(LocalError::Changed),
                (None, None) => 0,
                (None, Some(row)) if row.value.is_none() => row.revision.get(),
                (None, Some(_)) => return Err(LocalError::Refused),
            };
            let held: usize = state.spaces.values().map(|row| row.records.len()).sum();
            if current.is_none() && held >= model::MAX_RECORDS {
                return Err(LocalError::Full);
            }
            if writes.as_deref() != Some(space.as_str()) {
                actions.push(Action::Select {
                    read: reads,
                    write: Some(space.to_string()),
                    expected_revision: profile_revision,
                });
                effects.push(LocalEffect::WritesTo {
                    space: space.clone(),
                    replaces: writes.map(Zeroizing::new),
                });
            }
            let scope = write_scope(&space);
            let needed = after(context.now, REVIEW)?;
            if !state
                .grant(context, &scope)
                .is_ok_and(|grant| grant.expires_at >= needed)
            {
                let until = after(context.now, SAVING)?;
                actions.push(grant_until(scope, until));
                effects.push(LocalEffect::MaySave { space, until });
            }
            if state
                .grant(context, &GrantScope::record(Right::Read, &selected))
                .is_ok()
            {
                effects.push(LocalEffect::ReadEnds);
            }
            actions.push(Action::Write {
                selector,
                expected_revision,
                derived_from: None,
            });
            touched = Some(selected);
        }
        LocalChange::Release { space, fact } => {
            let selected = Selector {
                space: space.to_string(),
                fact: fact.to_string(),
            }
            .checked()
            .map_err(host)?;
            let mut until = after(context.now, READING)?;
            let (_, value) = state.live_record(&selected).map_err(host)?;
            for origin in &value.origins {
                until = until.min(
                    state
                        .origin_deadline(context, origin, &selected.space)
                        .map_err(host)?,
                );
            }
            if !reads.contains(&selected.space) {
                if reads.len() >= MAX_SELECTION {
                    return Err(LocalError::Full);
                }
                let mut read = reads;
                read.push(space.to_string());
                actions.push(Action::Select {
                    read,
                    write: writes,
                    expected_revision: profile_revision,
                });
                effects.push(LocalEffect::Reads {
                    space: space.clone(),
                });
            }
            actions.push(grant_until(
                GrantScope::record(Right::Read, &selected),
                until,
            ));
            effects.push(LocalEffect::MayRead { space, fact, until });
        }
        LocalChange::Forget {
            space,
            fact,
            expected,
        } => {
            let selector = Selector {
                space: space.to_string(),
                fact: fact.to_string(),
            };
            touched = Some(selector.checked().map_err(host)?);
            actions.push(Action::Forget {
                selector,
                expected_revision: expected.get(),
            });
        }
    }
    if !state.make_room(actions.len(), cleaning) {
        return Err(LocalError::Full);
    }
    let (records, turns) = (live_records(&state), state.turns.len());
    let steps = actions.len();
    for (step, action) in actions.iter().enumerate() {
        let last = step + 1 == steps;
        let next = revision_of(base, step)
            .and_then(NonZeroU64::new)
            .ok_or(LocalError::Unavailable)?;
        // A committed write would seal its text. Only the last step can be
        // one, and it stays a preview.
        let text = body.as_ref().filter(|_| last).map(|text| text.as_str());
        state
            .apply(context, action, text, next, !last, None)
            .map_err(host)?;
    }
    // A preview of a write keeps what the commit withdraws.
    if let Some(selector) = &touched {
        state.clear_record_grants(selector);
    }
    let gone = records
        .saturating_sub(live_records(&state))
        .saturating_sub(usize::from(cleaning));
    if gone > 0 {
        effects.push(LocalEffect::RemovesRecords(count(gone)));
    }
    let gone = turns.saturating_sub(state.turns.len());
    if gone > 0 {
        effects.push(LocalEffect::RemovesTurns(count(gone)));
    }
    Ok(Plan {
        actions,
        effects,
        body,
        base,
    })
}

/// Finds out why a stored question would be refused, and how long its records
/// can be read. The reservation decides again by itself.
fn readable(
    context: &Context<'_>,
    mut state: State,
    thread: &str,
    previous: Option<&str>,
    records: &[LocalRecordUse],
    selectors: &[RecordSelector],
) -> Result<Timestamp, LocalError> {
    let host = |error: HostError| LocalError::from(&error);
    let stores = state.transcript.stores();
    if let Some(id) = previous {
        let HistoryReport { turns } = parsed(state.history(thread).map_err(host)?).map_err(host)?;
        if !stores || !turns.iter().any(|turn| turn.turn == id && turn.answered) {
            return Err(LocalError::Continuation);
        }
    }
    state.retire_due_turns(context.now);
    if (stores && state.turns.len() >= MAX_TURNS)
        || !state.make_room(if stores { 2 } else { 1 }, false)
    {
        return Err(LocalError::Full);
    }
    let mut until = after(context.now, REVIEW)?;
    for (selector, used) in selectors.iter().zip(records) {
        let (record, _, _, end) = state
            .read_right(context, selector)
            .map_err(|_| LocalError::Unreadable)?;
        if record.revision != used.revision {
            return Err(LocalError::Changed);
        }
        until = until.min(end);
    }
    Ok(until)
}

impl LocalConversations {
    /// `device` is the exact ID of an enrolled Owner device for an installed
    /// assistant, and otherwise `None` or the name of this node. `assistant`
    /// is a `choice` of [`assistants`] or an exact instance ID. Without it
    /// there must be exactly one.
    pub(crate) fn open(
        home: &Path,
        device: Option<&str>,
        assistant: Option<&str>,
        mode: LocalMode,
    ) -> Result<Self, LocalError> {
        let listed = installed(home)?.len();
        let known = if listed == 0 {
            super::device::assistants(home).map_err(|_| LocalError::Unavailable)?
        } else {
            Vec::new()
        };
        if assistant.is_none() && listed + known.len() > 1 {
            return Err(LocalError::AssistantRequired);
        }
        let own = match (device, known.first()) {
            (Some(device), _) => device,
            (None, Some(own)) => own.node.as_str(),
            (None, None) if listed == 0 => return Err(LocalError::NoAssistant),
            (None, None) => return Err(LocalError::DeviceRequired),
        };
        let device = DeviceId::try_from_str(own).map_err(|_| LocalError::Refused)?;
        let mut opened = Self {
            home: home.to_owned(),
            device,
            assistant: assistant.unwrap_or_default().to_owned(),
            mode,
            chat: None,
        };
        // Later calls mean exactly this assistant, also when another one is
        // selected at its host meanwhile.
        opened.assistant = opened.live(&opened.presence(), |context, _, _, check| {
            let name = match context.owner {
                MemoryOwner::Installed { catalog, .. } => {
                    catalog.instance.instance_id.as_str().to_owned()
                }
                MemoryOwner::Device(owner) => super::device::reference(owner.verified())?,
            };
            check()?;
            Ok(name)
        })?;
        Ok(opened)
    }

    pub(crate) fn mode(&self) -> LocalMode {
        self.mode
    }

    /// Admission for everything that opens no single record. A temporary
    /// conversation keeps its own, which a paused assistant does not pass.
    fn presence(&self) -> Action {
        match self.mode {
            LocalMode::Temporary => Action::Temporary(Temporary {
                provider: String::new(),
                model: String::new(),
                allow_api: false,
            }),
            LocalMode::Local | LocalMode::Private => Action::Status,
        }
    }

    fn requested(&self) -> Option<&str> {
        Some(self.assistant.as_str()).filter(|name| !name.is_empty())
    }

    fn live<T>(
        &self,
        action: &Action,
        run: impl FnOnce(
            &Context<'_>,
            &Namespace,
            ContentDigest,
            &dyn Fn() -> Result<(), HostError>,
        ) -> Result<T, HostError>,
    ) -> Result<T, LocalError> {
        let mut reason = None;
        let result = super::with_live(
            &self.home,
            &self.device,
            self.requested(),
            self.mode.storage(),
            action,
            |context, namespace, scope, check| {
                run(context, namespace, scope, check)
                    .inspect_err(|error| reason = Some(LocalError::from(error)))
            },
        );
        result.map_err(|error| match reason {
            Some(reason) => reason,
            None if error == super::device::NO_ASSISTANT => LocalError::NoAssistant,
            None => LocalError::Unavailable,
        })
    }

    /// Look at the stored state. Creates and changes nothing.
    fn view<T>(
        &self,
        look: impl FnOnce(&Context<'_>, State) -> Result<T, HostError>,
    ) -> Result<T, LocalError> {
        if self.mode == LocalMode::Temporary {
            return Err(LocalError::Refused);
        }
        self.live(&Action::Status, |context, namespace, _, check| {
            let mut store = store::Store::open(context.instance, namespace, false)?;
            let seen = look(context, store.read()?)?;
            store.current()?;
            check()?;
            Ok(seen)
        })
    }

    fn call(&self, args: &SpaceArgs, body: Option<&str>) -> Result<Value, LocalError> {
        if self.mode == LocalMode::Temporary {
            return Err(LocalError::Refused);
        }
        self.live(&args.action, |context, namespace, scope, check| {
            execute(context, namespace, args, body, scope, check)
        })
    }

    /// Revision that a change was written with. `None` if it certainly was not.
    fn written(&self, id: Option<&str>) -> Result<Option<NonZeroU64>, LocalError> {
        self.view(|_, state| {
            let id = id.ok_or_else(unavailable)?;
            let key = digest(&("uia-space-mutation/v1", &state.namespace, id))?.to_string();
            Ok(state.receipts.get(&key).map(|receipt| receipt.revision))
        })
    }

    fn args(&self, mutation_id: Option<String>, action: Action) -> SpaceArgs {
        SpaceArgs {
            mode: self.mode.storage(),
            mutation_id,
            confirm: None,
            action,
        }
    }

    /// What applies now, for one conversation if it is given.
    pub(crate) fn summary(&self, thread: Option<&str>) -> Result<LocalSummary, LocalError> {
        let about = |context: &Context<'_>| -> Result<_, HostError> {
            Ok(match context.owner {
                MemoryOwner::Installed { catalog, .. } => {
                    // A private conversation loads no configuration at all.
                    let name = (self.mode != LocalMode::Private)
                        .then(|| {
                            let profile = harw_home::active_profile_name(context.home);
                            installed_profile_base(context.home, &profile, catalog).ok()
                        })
                        .flatten()
                        .and_then(|(persona, _)| persona.name().map(str::to_owned));
                    (
                        catalog.coordinator_node.as_str().to_owned(),
                        name.unwrap_or_else(|| context.instance_label().to_owned()),
                        LocalDefinition::Installed,
                    )
                }
                MemoryOwner::Device(owner) => {
                    let verified = owner.verified();
                    (
                        verified.host.as_str().to_owned(),
                        verified.display_name.clone(),
                        last_verified(verified.last_verified_unix)?,
                    )
                }
            })
        };
        if self.mode == LocalMode::Temporary {
            return self.live(&self.presence(), |context, _, _, check| {
                let (host, assistant, definition) = about(context)?;
                check()?;
                Ok(LocalSummary {
                    host,
                    assistant,
                    definition,
                    reads: Vec::new(),
                    writes: None,
                    transcript: LocalTranscript::Off,
                })
            });
        }
        if thread.is_some_and(|name| !valid_fact_name(name)) {
            return Err(LocalError::Refused);
        }
        self.view(|context, state| {
            let (host, assistant, definition) = about(context)?;
            let selection = state.profiles.get(&context.identity.slot()?);
            let reads = match thread {
                Some(name) => state.effective(context, Conversation::Thread(name))?.read,
                None => selection.map(|row| row.read.clone()).unwrap_or_default(),
            };
            Ok(LocalSummary {
                host,
                assistant,
                definition,
                reads: reads
                    .into_iter()
                    .filter(|name| state.online(name).is_ok())
                    .map(Zeroizing::new)
                    .collect(),
                writes: selection.and_then(|row| row.write.as_deref()).map(private),
                transcript: LocalTranscript::of(state.transcript)?,
            })
        })
    }

    /// The models of this mode.
    pub(crate) fn models(&self) -> Result<LocalModels, LocalError> {
        self.live(&self.presence(), |_, _, _, check| check())?;
        Ok(LocalModels {
            embedded: embedded_models(&self.home).map_err(|_| LocalError::Unavailable)?,
            embedded_supported: cfg!(feature = "uia-local-llama"),
            api: match self.mode {
                LocalMode::Private => LocalApiModels::NotOffered,
                LocalMode::Local | LocalMode::Temporary => api_models(&self.home)
                    .map_or(LocalApiModels::Unreadable, LocalApiModels::Listed),
            },
        })
    }

    /// Stored conversations, the latest first.
    pub(crate) fn threads(&self) -> Result<Vec<LocalThread>, LocalError> {
        let mut rows = self.view(|_, state| {
            // The name is the only field of a turn that is read here.
            let names = state
                .turns
                .values()
                .map(|turn| {
                    let value = serde_json::to_value(turn).map_err(|_| unavailable())?;
                    parsed::<ThreadOf>(value).map(|row| row.thread)
                })
                .collect::<Result<BTreeSet<_>, HostError>>()?;
            let mut rows = Vec::new();
            for name in names {
                // Without the turns past their end.
                let HistoryReport { turns } = parsed(state.history(&name)?)?;
                if !turns.is_empty() {
                    rows.push(LocalThread {
                        name: Zeroizing::new(name),
                        turns: count(turns.len()),
                        last: turns.iter().map(|turn| turn.requested).max(),
                    });
                }
            }
            Ok(rows)
        })?;
        rows.sort_by_key(|row| std::cmp::Reverse(row.last));
        Ok(rows)
    }

    /// Stored questions of one conversation, oldest first. An unknown name
    /// has none.
    pub(crate) fn history(&self, thread: &str) -> Result<Vec<LocalTurnRow>, LocalError> {
        let action = Action::History {
            thread: thread.to_owned(),
        };
        let report = self.call(&self.args(None, action), None)?;
        let HistoryReport { turns } = parsed(report).map_err(|error| LocalError::from(&error))?;
        Ok(turns
            .into_iter()
            .map(|row| LocalTurnRow {
                id: row.turn,
                requested: row.requested,
                answered: row.answered,
                processor: row.processor.into(),
                previous: row.previous,
            })
            .collect())
    }

    /// Text of one stored question.
    pub(crate) fn turn(&self, id: &str) -> Result<LocalTurn, LocalError> {
        let action = Action::ShowTurn {
            turn: id.to_owned(),
        };
        let mut report = self
            .call(&self.args(None, action), None)
            .map_err(LocalError::withheld)?;
        let sources: Vec<UsedSource> = field(&mut report, "sources")?;
        let remote: Vec<RemoteName> = if report.get("remote_sources").is_some() {
            field(&mut report, "remote_sources")?
        } else {
            Vec::new()
        };
        Ok(LocalTurn {
            id: field(&mut report, "turn")?,
            question: text(&mut report, "question")?,
            answer: text(&mut report, "answer")?,
            records: sources
                .into_iter()
                .map(|source| LocalRecordUse {
                    space: Zeroizing::new(source.selector.space),
                    fact: Zeroizing::new(source.selector.fact),
                    revision: source.revision,
                })
                .collect(),
            remote: remote.into_iter().map(|source| source.alias).collect(),
        })
    }

    /// All spaces of this device in this mode.
    pub(crate) fn spaces(&self) -> Result<Vec<LocalSpace>, LocalError> {
        self.view(|context, state| {
            let selection = state.profiles.get(&context.identity.slot()?);
            let due = state.due(context.now);
            Ok(state
                .spaces
                .iter()
                .filter(|(_, space)| space.visible(context))
                .map(|(name, space)| LocalSpace {
                    name: private(name),
                    online: space.online,
                    read_only: space.external.is_some(),
                    reads: selection.is_some_and(|row| row.read.contains(name)),
                    writes: selection.is_some_and(|row| row.write.as_ref() == Some(name)),
                    records: space.external.is_none().then(|| {
                        count(
                            space
                                .records
                                .iter()
                                .filter(|(fact, record)| {
                                    record.value.is_some()
                                        && !due.contains(&RecordSelector {
                                            space: name.clone(),
                                            fact: (*fact).clone(),
                                        })
                                })
                                .count(),
                        )
                    }),
                })
                .collect())
        })
    }

    /// Records of one space, without forgotten ones.
    pub(crate) fn records(&self, space: &str) -> Result<Vec<LocalRecordRow>, LocalError> {
        self.view(|context, state| {
            let target = state
                .spaces
                .get(space)
                .filter(|space| space.visible(context))
                .ok_or_else(unavailable)?;
            let due = state.due(context.now);
            Ok(target
                .records
                .iter()
                .filter(|(_, record)| record.value.is_some())
                .filter_map(|(fact, record)| {
                    let selector = RecordSelector {
                        space: space.to_owned(),
                        fact: fact.clone(),
                    };
                    if due.contains(&selector) {
                        return None;
                    }
                    let access = match state.read_right(context, &selector) {
                        Ok((_, _, _, until)) if context.now < until => LocalAccess::Until(until),
                        _ => LocalAccess::Closed,
                    };
                    Some(LocalRecordRow {
                        fact: private(fact),
                        revision: record.revision,
                        updated: record.updated,
                        access,
                    })
                })
                .collect())
        })
    }

    /// Text of one released record.
    pub(crate) fn record(&self, space: &str, fact: &str) -> Result<LocalRecord, LocalError> {
        let action = Action::Read(Selector {
            space: space.to_owned(),
            fact: fact.to_owned(),
        });
        let mut report = self
            .call(&self.args(None, action), None)
            .map_err(LocalError::withheld)?;
        let selector: RecordSelector = field(&mut report, "selector")?;
        let mut text = text(&mut report, "text")?;
        // Saving adds exactly this line break.
        if text.ends_with('\n') {
            text.pop();
        }
        Ok(LocalRecord {
            space: Zeroizing::new(selector.space),
            fact: Zeroizing::new(selector.fact),
            revision: field(&mut report, "revision")?,
            updated: field(&mut report, "updated")?,
            text,
        })
    }

    /// Reviews a change and writes nothing.
    pub(crate) fn review_change(
        &self,
        change: LocalChange,
    ) -> Result<LocalChangeReview, LocalError> {
        let Plan {
            actions,
            effects,
            body,
            base,
        } = self.view(|context, state| Ok(plan(context, state, change)))??;
        let expires_at = after(Timestamp::now(), REVIEW)?;
        let steps = actions
            .into_iter()
            .map(|action| Ok(self.args(Some(fresh_id("change")?), action)))
            .collect::<Result<Vec<_>, LocalError>>()?;
        let only = steps.len() == 1;
        let step = steps.first().ok_or(LocalError::Unavailable)?;
        let mut report = self.call(step, body.as_deref().filter(|_| only).map(String::as_str))?;
        if !at_revision(&report, "preview", base, 0) {
            return Err(LocalError::Changed);
        }
        let first: String = field(&mut report, "confirmation")?;
        // Covers the whole plan and not only its first step.
        let confirmation = digest(&(
            "uia-local-change/v1",
            &first,
            base,
            steps
                .iter()
                .map(|step| (&step.mutation_id, &step.action))
                .collect::<Vec<_>>(),
            body.as_ref().map(|text| ContentDigest::of(text.as_bytes())),
        ))
        .map_err(|error| LocalError::from(&error))?
        .to_string();
        Ok(LocalChangeReview {
            id: fresh_id("review")?,
            confirmation,
            effects,
            expires_at,
            steps,
            body,
            first,
            base,
        })
    }

    /// Applies exactly the reviewed change. Each step needs the state that the
    /// one before it left, so a change from elsewhere ends it. Nothing is
    /// repeated.
    pub(crate) fn apply_change(&self, review: LocalChangeReview) -> LocalApplied {
        let LocalChangeReview {
            expires_at,
            steps,
            body,
            first,
            base,
            ..
        } = review;
        if Timestamp::now() >= expires_at {
            return LocalApplied::Refused(LocalError::Expired);
        }
        let last = steps.len().saturating_sub(1);
        let mut token = Some(first);
        for (step, mut args) in steps.into_iter().enumerate() {
            let refused = |error| {
                if step == 0 {
                    LocalApplied::Refused(error)
                } else {
                    LocalApplied::Partly(error)
                }
            };
            let text = body
                .as_ref()
                .filter(|_| step == last)
                .map(|text| text.as_str());
            let confirm = match token.take() {
                Some(token) => token,
                None => match self.call(&args, text) {
                    Ok(mut report) if at_revision(&report, "preview", base, step) => {
                        match field(&mut report, "confirmation") {
                            Ok(token) => token,
                            Err(error) => return refused(error),
                        }
                    }
                    Ok(_) => return refused(LocalError::Changed),
                    Err(error) => return refused(error),
                },
            };
            args.confirm = Some(confirm);
            match self.call(&args, text) {
                Ok(report) if at_revision(&report, "applied", base, step) => {}
                Ok(_) => return LocalApplied::Unknown,
                Err(error) => match self.written(args.mutation_id.as_deref()) {
                    Ok(None) => return refused(error),
                    Ok(Some(revision)) if Some(revision.get()) == revision_of(base, step) => {}
                    _ => return LocalApplied::Unknown,
                },
            }
        }
        LocalApplied::Done
    }

    /// Reviews a question. It writes nothing and sends nothing.
    pub(crate) fn prepare(&self, question: LocalQuestion) -> Result<LocalReview, LocalError> {
        let LocalModel {
            provider, place, ..
        } = &question.processor;
        let api = matches!(place, LocalPlace::Api { .. });
        // Before any configuration, file or key is read.
        if api == (provider == LOCAL_GGUF) || (api && self.mode == LocalMode::Private) {
            return Err(LocalError::Refused);
        }
        if !api && !cfg!(feature = "uia-local-llama") {
            return Err(LocalError::Unsupported);
        }
        if question.text.len() > MAX_STDIN_BYTES {
            return Err(LocalError::TooLong);
        }
        if !valid_fact_body(&question.text) {
            return Err(LocalError::Refused);
        }
        if self.mode == LocalMode::Temporary {
            self.prepare_temporary(question, api)
        } else {
            self.prepare_stored(question, api)
        }
    }

    fn prepare_stored(
        &self,
        question: LocalQuestion,
        api: bool,
    ) -> Result<LocalReview, LocalError> {
        let LocalQuestion {
            thread,
            text,
            records,
            previous,
            processor,
        } = question;
        let thread = thread
            .filter(|name| valid_fact_name(name))
            .ok_or(LocalError::Refused)?;
        let selectors = records
            .iter()
            .map(|record| RecordSelector {
                space: record.space.to_string(),
                fact: record.fact.to_string(),
            })
            .collect::<Vec<_>>();
        if selectors.len() > MAX_SELECTION
            || selectors
                .iter()
                .enumerate()
                .any(|(at, row)| !row.valid() || selectors[..at].contains(row))
        {
            return Err(LocalError::Refused);
        }
        let until = self.view(|context, state| {
            Ok(readable(
                context,
                state,
                &thread,
                previous.as_deref(),
                &records,
                &selectors,
            ))
        })??;
        let query = Ask {
            thread: thread.to_string(),
            previous: previous.clone(),
            records: (!selectors.is_empty()).then(|| {
                selectors
                    .iter()
                    .map(|row| format!("{}:{}", row.space, row.fact))
                    .collect::<Vec<_>>()
                    .join(",")
            }),
            persona: false,
            provider: processor.provider.clone(),
            model: processor.model.clone(),
            allow_api: api,
            expires_at: until.to_string(),
            sources: Vec::new(),
            store_turn: false,
        };
        let turn = fresh_id("turn")?;
        let review = match inference::prepare_mixed(&self.request(&turn, &query, &text)) {
            Ok(Prepared::Review(review)) => review,
            Ok(Prepared::Replayed(_)) => return Err(LocalError::Unavailable),
            Err(Refusal::Unsupported) => return Err(LocalError::Unsupported),
            Err(Refusal::Refused(_) | Refusal::Spent(_)) if previous.is_some() => {
                return Err(LocalError::Continuation);
            }
            Err(Refusal::Refused(_) | Refusal::Spent(_)) => return Err(LocalError::Refused),
        };
        let host = |error: HostError| LocalError::from(&error);
        let route = serde_json::to_value(&review.processor).map_err(|_| LocalError::Unavailable)?;
        let same = review.turn == turn
            && review.thread == *thread
            && review.previous == previous
            && review.remote_sources.is_empty()
            && review.sources.len() == records.len()
            && review
                .sources
                .iter()
                .zip(selectors.iter().zip(&records))
                .all(|(source, (selector, record))| {
                    source.selector == *selector && source.revision == record.revision
                })
            && LocalModel::from(parsed::<Route>(route).map_err(host)?) == processor;
        if !same {
            return Err(LocalError::Changed);
        }
        Ok(LocalReview {
            turn,
            mode: self.mode,
            thread: Some(thread),
            question: text,
            records,
            previous,
            carried: 0,
            processor,
            expires_at: review.expires_at,
            transcript: LocalTranscript::of(review.transcript).map_err(host)?,
            stores_turn: review.stores_turn,
            confirmation: review.confirmation,
            prepared: Prepare::Stored(Box::new(query)),
        })
    }

    fn request<'a>(&'a self, id: &'a str, query: &'a Ask, question: &'a str) -> Request<'a> {
        Request {
            home: &self.home,
            device: &self.device,
            requested: self.requested(),
            mode: self.mode.storage(),
            id,
            query,
            question,
        }
    }

    fn prepare_temporary(
        &self,
        question: LocalQuestion,
        api: bool,
    ) -> Result<LocalReview, LocalError> {
        let LocalQuestion {
            thread,
            text,
            records,
            previous,
            processor,
        } = question;
        if thread.is_some() || !records.is_empty() || previous.is_some() {
            return Err(LocalError::Refused);
        }
        let action = Temporary {
            provider: processor.provider.clone(),
            model: processor.model.clone(),
            allow_api: api,
        };
        self.live(&Action::Temporary(action.clone()), |_, _, _, check| check())?;
        let open = self
            .chat
            .as_ref()
            .filter(|chat| chat.processor == processor);
        let (carried, fresh) = match open {
            Some(chat) => (chat.exchanges, None),
            None => (0, Some(self.start(&processor, action)?)),
        };
        let turn = fresh_id("turn")?;
        let expires_at = after(Timestamp::now(), REVIEW)?;
        let confirmation = approval(&turn, &text, &processor, carried, expires_at)?;
        Ok(LocalReview {
            turn,
            mode: self.mode,
            thread: None,
            question: text,
            records,
            previous,
            carried,
            processor,
            expires_at,
            transcript: LocalTranscript::Off,
            stores_turn: false,
            confirmation,
            prepared: Prepare::Temporary(fresh),
        })
    }

    /// Pins the model of a new temporary conversation. Opens no provider.
    fn start(&self, processor: &LocalModel, action: Temporary) -> Result<Box<Engine>, LocalError> {
        let route = Resolved::select(
            &self.home,
            Mode::Local,
            &action.provider,
            &action.model,
            action.allow_api,
        )
        .map_err(|_| LocalError::Unavailable)?;
        if shown(&route).map_err(|error| LocalError::from(&error))? != *processor {
            return Err(LocalError::Changed);
        }
        let (home, device) = (self.home.clone(), self.device.clone());
        let assistant = self.assistant.clone();
        let admission: PersonalWorkAdmission = Arc::new(move || {
            super::with_live(
                &home,
                &device,
                Some(&assistant),
                Mode::Local,
                &Action::Temporary(action.clone()),
                |_, _, _, check| check(),
            )
            .is_ok()
        });
        Engine::new(&self.home, route, Mode::Local, admission)
            .map(Box::new)
            .map_err(|_| LocalError::Refused)
    }

    /// Asks once. Every failure after the approval is used is
    /// [`LocalConfirmed::Unknown`].
    pub(crate) fn confirm(&mut self, review: LocalReview) -> LocalConfirmed {
        if review.mode != self.mode {
            return LocalConfirmed::Refused(LocalError::Changed);
        }
        if Timestamp::now() >= review.expires_at {
            return LocalConfirmed::Refused(LocalError::Expired);
        }
        match review.prepared {
            Prepare::Stored(ref query) => {
                let request = self.request(&review.turn, query, &review.question);
                match inference::dispatch_mixed(&request, &review.confirmation) {
                    Ok(Reply::Answered(answer)) => LocalConfirmed::Answered(LocalAnswer {
                        turn: answer.turn,
                        text: answer.text,
                        stored: answer.stored,
                        forgotten: 0,
                    }),
                    Ok(Reply::Replayed(row)) => LocalConfirmed::Used {
                        answered: row.answered,
                        stored: row.stored,
                    },
                    Err(Refusal::Unsupported) => LocalConfirmed::Refused(LocalError::Unsupported),
                    Err(Refusal::Refused(_)) => LocalConfirmed::Refused(LocalError::Changed),
                    Err(Refusal::Spent(_)) => LocalConfirmed::Unknown,
                }
            }
            Prepare::Temporary(fresh) => {
                let approved = approval(
                    &review.turn,
                    &review.question,
                    &review.processor,
                    review.carried,
                    review.expires_at,
                );
                if approved.as_ref() != Ok(&review.confirmation) {
                    return LocalConfirmed::Refused(LocalError::Changed);
                }
                if let Some(engine) = fresh {
                    self.chat = Some(Chat {
                        processor: review.processor.clone(),
                        engine,
                        exchanges: 0,
                    });
                }
                let Some(chat) = self.chat.as_mut() else {
                    return LocalConfirmed::Refused(LocalError::Ended);
                };
                if chat.processor != review.processor || chat.exchanges != review.carried {
                    return LocalConfirmed::Refused(LocalError::Changed);
                }
                match chat.engine.ask(&review.question) {
                    Ok(reply) => {
                        let forgotten = count(reply.forgotten);
                        chat.exchanges = chat.exchanges.saturating_sub(forgotten).saturating_add(1);
                        LocalConfirmed::Answered(LocalAnswer {
                            turn: review.turn,
                            text: reply.text,
                            stored: false,
                            forgotten,
                        })
                    }
                    // The conversation ends before a request is made.
                    Err(Refused::Ended(_)) => {
                        self.chat = None;
                        LocalConfirmed::Refused(LocalError::Ended)
                    }
                    Err(Refused::Retry(_)) => LocalConfirmed::Unknown,
                }
            }
        }
    }
}

/// Revision of the store after the given step of a change that began at `base`.
fn revision_of(base: u64, step: usize) -> Option<u64> {
    base.checked_add(1)?.checked_add(step as u64)
}

fn at_revision(report: &Value, state: &str, base: u64, step: usize) -> bool {
    let revision = report["revision"].as_u64();
    report["state"] == state && revision.is_some() && revision == revision_of(base, step)
}

/// Binds what a temporary question showed. Nothing of it is written.
fn approval(
    turn: &str,
    question: &str,
    processor: &LocalModel,
    carried: u32,
    expires_at: Timestamp,
) -> Result<String, LocalError> {
    let endpoint = match &processor.place {
        LocalPlace::InProcess => None,
        LocalPlace::Api { endpoint } => Some(endpoint),
    };
    digest(&(
        "uia-temporary-question/v1",
        turn,
        ContentDigest::of(question.as_bytes()),
        &processor.provider,
        &processor.model,
        endpoint,
        carried,
        expires_at,
    ))
    .map(|digest| digest.to_string())
    .map_err(|error| LocalError::from(&error))
}

#[cfg(test)]
mod tests;
