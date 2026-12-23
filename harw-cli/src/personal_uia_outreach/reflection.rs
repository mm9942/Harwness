//! One look back a day over what the owner said and what was verified. It is
//! off until the owner turns it on, and then stays on until it is withdrawn.
//!
//! The ledger holds references and digests, one cursor and one run. A turn is
//! a source only with a mark that was made after its commit, because the
//! transcript does not tell which turns may teach. The day is reserved before
//! the single request. After a stop, a timeout or an unclear answer it stays
//! used, and the same sources are never sent again.
//!
//! The answer changes nothing by itself. A note waits for the owner's review,
//! an opening takes the ordinary path of the contact policy, and a memory
//! suggestion waits with the others of its kind. A reminder, a research and an
//! open thread wait among the proposals of the conversation, the first two
//! with the question for their time or address. Everything else is only shown
//! in the report.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use harw_config::UiLanguage;
use harw_fsutil::entry_type_at;
use harw_memory::{facts::redact, learning_gate::looks_like_instruction};
use harw_protocol::uia::{
    AssistantBackgroundMode, AssistantCapability, AssistantInstanceKey, AssistantInstanceRef,
    AssistantIntentBody, AssistantIntentQuestion, AssistantNoticeKind, AssistantOwnerWorkReference,
    AssistantWorkState,
};
use harw_runtime::PersonalUiaComposer;
use harw_session_host::{
    AssistantInteractionCheck, HostError, PersonalUiaReceiptRequest, SessionHost,
    membership::VerifiedUserMembership,
    read_persistent_uia_completed_receipt,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantState,
};
use harw_session_store::{JobStore, TranscriptStore};
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::{ContentDigest, DeviceId, ItemId, SessionId, WorkId};
use jiff::{SignedDuration, Timestamp, civil, tz::TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Switch, accepted, authority, digest, driver, kinds,
    notices::{self, Writer},
    owner,
    policy::{AllowedTopic, Authorization, Basis, Outbox, Topic},
    storage::{self, Journal, Transaction, invalid},
};
use crate::{
    personal_uia_capabilities::activity::list::{self, WorkSources, WorkTarget},
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::Target,
    personal_uia_intents::{self, Draft, Filed},
    personal_uia_lifecycle::hosted_here,
    personal_uia_memory::{Finding, keep_finding},
    personal_uia_persona::learning::{may_remember, require_remembered},
    personal_uia_policy::{
        self, Bound, Budget, Decision, Demand, EffectivePolicy, Reservation, Usage, Want,
    },
    personal_uia_provision::{STORE, open_private},
    personal_uia_result::reviewed_cycle,
    personal_uia_workbench::setup::{Source, identity},
    session_serve_remote::personal_uia::load_profile,
};

const WORKER_LOCK: &str = ".reflection-driver.lock";

const MAX_TURNS: usize = 512;
const MAX_WORKS: usize = 256;
const MAX_EPISODES: usize = 64;
const MAX_CANDIDATES: usize = 5;
const MAX_REFS: usize = 4;
const MAX_SOURCES: usize = 64;
const MAX_SUMMARY_BYTES: usize = 1200;
/// The longest note field, counted in bytes.
const MAX_TEXT_BYTES: usize = 1600;
const MAX_REPORT_BYTES: usize = 4096;

/// Rows looked at again in one pass.
const MAX_HEALED: usize = 16;
/// The turn itself may still be running for this long.
const SETTLING: SignedDuration = SignedDuration::from_secs(120);
const TRY_AGAIN: SignedDuration = SignedDuration::from_secs(600);
const GIVE_UP: SignedDuration = SignedDuration::from_hours(24);

/// Bounds of one request. The composer checks its own limit again.
const MAX_REQUEST_BYTES: usize = 40 * 1024;
const MAX_REQUEST_TURNS: usize = 40;
const MAX_REQUEST_WORKS: usize = 8;
const MAX_REQUEST_TOPICS: usize = 4;
const ASKED_BYTES: usize = 700;
const ANSWERED_BYTES: usize = 300;
const TOPIC_BYTES: usize = 700;
const WALL_SECS: u64 = 45;

const DEFAULT_RETENTION_DAYS: u16 = 30;
const DELIVERY: SignedDuration = SignedDuration::from_hours(48);
const SHOWN: SignedDuration = SignedDuration::from_hours(30 * 24);

const NOTE: &str = "note";
const CONNECTION: &str = "connection";
const SUGGESTION: &str = "suggestion";
const FOLLOW_UP: &str = "follow_up";
const REMINDER: &str = "reminder";
const RESEARCH: &str = "research";

/// The standing choice of the owner. It has no end date and is bound to
/// neither a grant nor a configuration revision. If the device, its owner
/// tier or the destination no longer fits, it waits.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    device: DeviceId,
    owner: ContentDigest,
    /// Provider, model and endpoint of the reflection route.
    destination: ContentDigest,
    zone: String,
    from: civil::Time,
    at: Timestamp,
    /// Whether the topics allowed for contact may be sources too.
    topics: bool,
}

/// The completed pair of a noted message.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Done {
    assistant: ItemId,
    sequence: u64,
    witness: ContentDigest,
}

/// One noted message. It holds references only, never its text.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    source_instance: AssistantInstanceRef,
    config_revision: NonZeroU64,
    request: ItemId,
    user: ItemId,
    digest: ContentDigest,
    device: DeviceId,
    /// The setting that an explicit preference names, until it is consumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slot: Option<String>,
    /// Whether the look back may read this turn.
    #[serde(default)]
    reflect: bool,
    /// This message made its setting incomplete.
    #[serde(default)]
    opened_gap: bool,
    noted_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tried_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    done: Option<Done>,
}

impl Turn {
    fn reference(&self, done: &Done) -> AssistantOwnerWorkReference {
        AssistantOwnerWorkReference {
            version: AssistantOwnerWorkReference::VERSION,
            instance: self.source_instance.clone(),
            config_revision: self.config_revision,
            client_request_id: self.request.clone(),
            user_message: self.user.clone(),
            assistant_message: done.assistant.clone(),
            text_digest: self.digest,
        }
    }

    fn sequence(&self) -> Option<u64> {
        self.done.as_ref().map(|done| done.sequence)
    }
}

/// Consecutive turns that a look back has read.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Episode {
    first: ItemId,
    last: ItemId,
    first_sequence: u64,
    last_sequence: u64,
    started_at: Timestamp,
    ended_at: Timestamp,
    turns: u16,
    /// Over the ordered messages with their text digests.
    digest: ContentDigest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    /// Saved before the request. Only a dead pass leaves it behind.
    Reserved,
    /// The answer is stored and its proposals are being filed.
    Answered,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    NoChange,
    Reported,
    Refused,
    Uncertain,
    NotSent,
    Interrupted,
}

impl Outcome {
    /// The fixed reason of a job that ended without an answer.
    fn reason(self) -> &'static str {
        match self {
            Self::NoChange => "no_change",
            Self::Reported => "reported",
            Self::Refused => "refused",
            Self::Uncertain => "uncertain",
            Self::NotSent => "not_sent",
            Self::Interrupted => "interrupted",
        }
    }
}

/// Why a proposal of the model is not in the report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Dropped {
    Unsupported,
    SourceGone,
    Screened,
    FieldClosed,
    Duplicate,
    NoRoom,
    Invalid,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    day: civil::Date,
    job: WorkId,
    at: Timestamp,
    stage: Stage,
    #[serde(default)]
    outcome: Option<Outcome>,
    #[serde(default)]
    candidates: u8,
    #[serde(default)]
    dropped: BTreeMap<Dropped, u32>,
    /// None is unknown, never zero.
    #[serde(default)]
    tokens: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Ref {
    Turn {
        user: ItemId,
        at: Timestamp,
        witness: ContentDigest,
        /// Over the text of the message. None in an older ledger.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<ContentDigest>,
    },
    Work {
        trigger: WorkId,
        work: WorkId,
        receipt: ContentDigest,
        at: Timestamp,
    },
    Topic {
        space: String,
        fact: String,
        revision: u64,
        digest: ContentDigest,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    kind: String,
    #[serde(default)]
    field: Option<String>,
    text: String,
    sources: Vec<Ref>,
    /// Whether it also waits for the owner's decision, as a note or among the
    /// proposals of the conversation. None before it was filed.
    #[serde(default)]
    filed: Option<bool>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    id: WorkId,
    at: Timestamp,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    sources: Vec<Ref>,
    #[serde(default)]
    candidates: Vec<Proposal>,
    /// Turns that did not fit into the request.
    #[serde(default)]
    left_out: u64,
    /// Fixed before the first delivery, because a repeated one must be equal.
    #[serde(default)]
    text: Option<String>,
    retry_until: Timestamp,
    #[serde(default)]
    delivered: bool,
}

/// Everything the look back stores. No `Debug`, because a report is private.
#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Ledger {
    revision: u64,
    /// The conversation of all rows.
    session: Option<SessionId>,
    /// None means off.
    approval: Option<Approval>,
    turns: Vec<Turn>,
    /// The next position of the conversation that was not looked at yet.
    through: u64,
    /// Verified results that were looked at, oldest first.
    works: Vec<ContentDigest>,
    episodes: Vec<Episode>,
    last_state: Option<ContentDigest>,
    run: Option<Run>,
    report: Option<Report>,
    /// Turns that a limit dropped.
    left_out: u64,
}

impl Journal for Ledger {
    const PURPOSE: &'static str = "personal-reflection";
    const FILE: &'static str = "personal-reflection-v1.sealed";
    const LOCK: &'static str = ".personal-reflection.lock";

    /// Names of zones and settings come from other parts of the program, so an
    /// unknown one must not make the whole ledger unreadable.
    fn valid(&self) -> bool {
        let mut users = HashSet::new();
        let name = |text: &str| (1..=128).contains(&text.len());
        self.turns.len() <= MAX_TURNS
            && self.works.len() <= MAX_WORKS
            && self.episodes.len() <= MAX_EPISODES
            && self
                .turns
                .iter()
                .all(|turn| users.insert(&turn.user) && turn.slot.as_deref().is_none_or(name))
            && self
                .approval
                .as_ref()
                .is_none_or(|approval| (1..=64).contains(&approval.zone.len()))
            && self
                .run
                .as_ref()
                .is_none_or(|run| usize::from(run.candidates) <= MAX_CANDIDATES)
            && self.report.as_ref().is_none_or(Report::valid)
    }
}

impl Report {
    fn valid(&self) -> bool {
        let within = |text: &str, limit: usize| !text.trim().is_empty() && text.len() <= limit;
        self.candidates.len() <= MAX_CANDIDATES
            && self.sources.len() <= MAX_SOURCES
            && self
                .summary
                .as_deref()
                .is_none_or(|text| within(text, MAX_SUMMARY_BYTES))
            && self
                .text
                .as_deref()
                .is_none_or(|text| within(text, MAX_REPORT_BYTES))
            && self.candidates.iter().all(|row| {
                within(&row.text, MAX_TEXT_BYTES)
                    && within(&row.kind, 32)
                    && row.field.is_some() == (row.kind == NOTE)
                    && row.field.as_deref().is_none_or(|field| within(field, 64))
                    && (1..=MAX_REFS).contains(&row.sources.len())
            })
    }
}

impl Ledger {
    fn advance(&mut self) -> Result<(), HostError> {
        self.revision = self.revision.checked_add(1).ok_or_else(invalid)?;
        Ok(())
    }

    /// Rows of another conversation mean nothing here. The day stays used.
    fn align(&mut self, session: &SessionId) {
        if self.session.as_ref() == Some(session) {
            return;
        }
        if self.session.is_some() {
            self.turns.clear();
            self.episodes.clear();
            self.report = None;
            self.through = 0;
        }
        self.session = Some(session.clone());
    }

    fn position(&self, user: &ItemId) -> Option<usize> {
        self.turns.iter().position(|turn| &turn.user == user)
    }

    /// Add or complete one row. A full list first gives up the oldest source.
    fn put(&mut self, turn: Turn) {
        if let Some(index) = self.position(&turn.user) {
            let known = &mut self.turns[index];
            known.reflect |= turn.reflect;
            known.done = turn.done.or_else(|| known.done.take());
            known.slot = known.slot.take().or(turn.slot);
            return;
        }
        if self.turns.len() >= MAX_TURNS {
            let plain = |turn: &Turn| turn.slot.is_none();
            let index = self
                .turns
                .iter()
                .position(|turn| plain(turn) && turn.done.is_some())
                .or_else(|| self.turns.iter().position(plain))
                .unwrap_or(0);
            self.remove(index);
        }
        self.turns.push(turn);
    }

    /// Lose one row. A lost preference keeps its setting incomplete, so no
    /// other row may report it as complete again.
    fn remove(&mut self, index: usize) {
        let gone = self.turns.remove(index);
        if gone.reflect {
            self.left_out = self.left_out.saturating_add(1);
        }
        if gone.slot.is_some() {
            for turn in self.turns.iter_mut().filter(|turn| turn.slot == gone.slot) {
                turn.opened_gap = false;
            }
        }
    }

    fn lose(&mut self, user: &ItemId) {
        if let Some(index) = self.position(user) {
            self.remove(index);
        }
    }

    /// Whether settling this row makes its setting complete again.
    fn closes_gap(&self, user: &ItemId) -> bool {
        self.position(user).is_some_and(|index| {
            let turn = &self.turns[index];
            turn.opened_gap
                && !self
                    .turns
                    .iter()
                    .any(|other| other.user != turn.user && other.slot == turn.slot)
        })
    }

    /// The preference is consumed. An open gap passes to the next message
    /// that still waits for the same setting.
    fn settle(&mut self, user: &ItemId) {
        let Some(index) = self.position(user) else {
            return;
        };
        let turn = &mut self.turns[index];
        let slot = turn.slot.take();
        let gap = std::mem::take(&mut turn.opened_gap);
        if !turn.reflect {
            self.turns.remove(index);
        }
        if gap
            && slot.is_some()
            && let Some(next) = self.turns.iter_mut().find(|turn| turn.slot == slot)
        {
            next.opened_gap = true;
        }
    }

    /// Record a pair that was found later. A look back that already passed it
    /// does not go back.
    fn complete(&mut self, user: &ItemId, done: Done) {
        let Some(index) = self.position(user) else {
            return;
        };
        let turn = &mut self.turns[index];
        if turn.reflect && done.sequence < self.through {
            turn.reflect = false;
            self.left_out = self.left_out.saturating_add(1);
        }
        turn.done = Some(done);
        if !turn.reflect && turn.slot.is_none() {
            self.turns.remove(index);
        }
    }

    /// Rows whose outcome nobody recorded, the longest untried ones first.
    fn unsettled(&self, now: Timestamp) -> Vec<ItemId> {
        let passed =
            |at: Timestamp, wait: SignedDuration| at > now || now.duration_since(at) >= wait;
        let mut rows: Vec<&Turn> = self
            .turns
            .iter()
            .filter(|turn| {
                (turn.done.is_none() || turn.slot.is_some())
                    && passed(turn.noted_at, SETTLING)
                    && turn.tried_at.is_none_or(|at| passed(at, TRY_AGAIN))
            })
            .collect();
        rows.sort_by_key(|turn| turn.tried_at);
        rows.into_iter()
            .take(MAX_HEALED)
            .map(|turn| turn.user.clone())
            .collect()
    }

    /// Completed turns after the cursor, oldest first.
    fn fresh(&self) -> Vec<Turn> {
        let mut rows: Vec<Turn> = self
            .turns
            .iter()
            .filter(|turn| turn.reflect && turn.sequence().is_some_and(|at| at >= self.through))
            .cloned()
            .collect();
        rows.sort_by_key(Turn::sequence);
        rows
    }

    fn holds_memory(&self) -> bool {
        self.turns.iter().any(|turn| turn.reflect)
            || !self.episodes.is_empty()
            || self.report.is_some()
    }

    /// The conversation may no longer be remembered. Waiting preferences stay
    /// for their own check.
    fn forget(&mut self) {
        for turn in &mut self.turns {
            turn.reflect = false;
        }
        self.turns.retain(|turn| turn.slot.is_some());
        self.episodes.clear();
        self.report = None;
        if let Some(run) = &mut self.run
            && run.stage != Stage::Done
        {
            run.stage = Stage::Done;
            run.outcome = Some(Outcome::Interrupted);
        }
    }

    fn withdraw(&mut self) {
        self.approval = None;
        self.forget();
    }

    fn outdated(&self, oldest: Timestamp) -> bool {
        self.episodes.iter().any(|row| row.ended_at < oldest)
            || self.expired_report(oldest).is_some()
    }

    fn expired_report(&self, oldest: Timestamp) -> Option<&Report> {
        let filing = self
            .run
            .as_ref()
            .is_some_and(|run| run.stage == Stage::Answered);
        self.report
            .as_ref()
            .filter(|report| !filing && report.at < oldest)
    }

    fn expire(&mut self, oldest: Timestamp) {
        self.episodes.retain(|row| row.ended_at >= oldest);
        if self.expired_report(oldest).is_some() {
            self.report = None;
        }
    }

    fn reserve(&mut self, day: civil::Date, job: WorkId, state: ContentDigest, at: Timestamp) {
        self.last_state = Some(state);
        self.run = Some(Run {
            day,
            job,
            at,
            stage: Stage::Reserved,
            outcome: None,
            candidates: 0,
            dropped: BTreeMap::new(),
            tokens: None,
        });
    }

    /// End the run without a report. The sources and the cursor stay.
    fn finish(&mut self, job: &WorkId, outcome: Outcome, tokens: Option<u64>) {
        if let Some(run) = &mut self.run
            && &run.job == job
            && run.stage != Stage::Done
        {
            run.stage = Stage::Done;
            run.outcome = Some(outcome);
            run.tokens = tokens.or(run.tokens);
        }
    }

    /// Take a valid answer. Only here does the cursor move.
    fn accept(
        &mut self,
        job: &WorkId,
        read: Read,
        report: Option<Report>,
        dropped: BTreeMap<Dropped, u32>,
        tokens: Option<u64>,
    ) -> Result<(), HostError> {
        let run = self
            .run
            .as_mut()
            .filter(|run| &run.job == job && run.stage == Stage::Reserved)
            .ok_or(HostError::Revoked)?;
        run.tokens = tokens;
        run.dropped = dropped;
        if let Some(report) = report {
            run.stage = Stage::Answered;
            run.candidates = u8::try_from(report.candidates.len()).map_err(|_| invalid())?;
            self.report = Some(report);
        } else {
            run.stage = Stage::Done;
            run.outcome = Some(Outcome::NoChange);
        }
        self.through = self.through.max(read.through);
        let mut passed = 0_u64;
        for turn in &mut self.turns {
            if turn.reflect && turn.sequence().is_some_and(|at| at < self.through) {
                turn.reflect = false;
                passed = passed.saturating_add(1);
            }
        }
        self.turns
            .retain(|turn| turn.reflect || turn.slot.is_some());
        self.left_out = self
            .left_out
            .saturating_add(passed.saturating_sub(read.turns));
        self.works.extend(read.works);
        let excess = self.works.len().saturating_sub(MAX_WORKS);
        self.works.drain(..excess);
        self.episodes.extend(read.episodes);
        let excess = self.episodes.len().saturating_sub(MAX_EPISODES);
        self.episodes.drain(..excess);
        Ok(())
    }

    /// The proposals were filed. Without anything left to show there is no
    /// report. None if another change ended the run.
    fn filed(&mut self, report: Option<Report>, dropped: Vec<Dropped>) {
        let Some(run) = self
            .run
            .as_mut()
            .filter(|run| run.stage == Stage::Answered && self.report.is_some())
        else {
            return;
        };
        for reason in dropped {
            *run.dropped.entry(reason).or_insert(0) += 1;
        }
        run.stage = Stage::Done;
        run.candidates = report
            .as_ref()
            .and_then(|report| u8::try_from(report.candidates.len()).ok())
            .unwrap_or(0);
        run.outcome = Some(if report.is_some() {
            Outcome::Reported
        } else {
            Outcome::NoChange
        });
        self.report = report;
    }
}

/// What a valid answer consumed.
struct Read {
    /// The next position after every turn that was considered.
    through: u64,
    /// Turns that were part of the request.
    turns: u64,
    works: Vec<ContentDigest>,
    episodes: Vec<Episode>,
}

/// The day to use, or None if nothing is due. A day at or before the last one
/// never runs, so a clock that was set back repeats nothing.
fn due(approval: &Approval, run: Option<&Run>, now: Timestamp) -> Option<civil::Date> {
    let local = now.to_zoned(TimeZone::get(&approval.zone).ok()?);
    let today = local.date();
    (local.time() >= approval.from && run.is_none_or(|run| run.day < today)).then_some(today)
}

fn busy() -> HostError {
    HostError::Busy("Personal UIA look back is changing".into())
}

/// A right or a source that is no longer there.
fn gone(error: &HostError) -> bool {
    matches!(
        error,
        HostError::Revoked | HostError::NotFound | HostError::Denied(_)
    )
}

fn language(home: &Path) -> UiLanguage {
    crate::onboarding::setup_language(home).unwrap_or(UiLanguage::English)
}

fn allows(policy: &EffectivePolicy, topic: &Topic) -> bool {
    policy.runs(AssistantBackgroundMode::Observe) && policy.topic(&[&topic.fact, &topic.space])
}

/// Whether the owner's policy and the choice for this conversation let the
/// assistant look back now. Unreadable means no.
fn permits(dir: &File, catalog: &PersonalUiaCatalog, record: &PersonalUiaRecord) -> bool {
    let policy = personal_uia_policy::current(catalog, record);
    policy.runs(AssistantBackgroundMode::Observe)
        && policy.captures_memory()
        && may_remember(dir, &record.canonical_session)
}

fn cut(text: &str, limit: usize) -> &str {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.get(..end).unwrap_or_default()
}

/// Remove secrets first, so that a cut cannot leave the half of one.
fn quoted(text: &str, limit: usize) -> String {
    cut(redact(text).trim(), limit).trim_end().to_owned()
}

/// Neither a secret nor an instruction.
fn clean(text: &str) -> bool {
    redact(text) == text && !looks_like_instruction(text)
}

/// The marks and the waiting preferences of the learning side. Every caller
/// holds the exact instance and its epoch.
impl Target {
    /// Whether anybody wants this turn noted. This takes no lock and creates
    /// nothing, so an instance without a look back stays as it is.
    pub(crate) fn wants_turn(
        &self,
        dir: &File,
        record: &PersonalUiaRecord,
        directive: bool,
    ) -> Result<bool, HostError> {
        Ok(directive
            || storage::read::<Ledger>(dir, &record.instance)?
                .approval
                .is_some())
    }

    /// Note a message before it is sent.
    pub(crate) fn expect_turn(
        &self,
        dir: &File,
        record: &PersonalUiaRecord,
        instance: &AssistantInstanceRef,
        (request, user): (&ItemId, &ItemId),
        text_digest: ContentDigest,
        slot: Option<String>,
    ) -> Result<(), HostError> {
        note_turn(
            dir,
            record,
            Turn {
                source_instance: instance.clone(),
                config_revision: record.config_revision,
                request: request.clone(),
                user: user.clone(),
                digest: text_digest,
                device: self.member().device.clone(),
                slot,
                reflect: false,
                opened_gap: false,
                noted_at: Timestamp::now(),
                tried_at: None,
                done: None,
            },
        )
        .map(drop)
    }

    /// Mark a completed pair whose receipt the caller verified. False means
    /// that nothing wants it and nothing was stored.
    pub(crate) fn mark_turn(
        &self,
        dir: &File,
        record: &PersonalUiaRecord,
        source: &AssistantOwnerWorkReference,
        slot: Option<String>,
        (sequence, witness): (u64, ContentDigest),
    ) -> Result<bool, HostError> {
        note_turn(
            dir,
            record,
            Turn {
                source_instance: source.instance.clone(),
                config_revision: source.config_revision,
                request: source.client_request_id.clone(),
                user: source.user_message.clone(),
                digest: source.text_digest,
                device: self.member().device.clone(),
                slot,
                reflect: false,
                opened_gap: false,
                noted_at: Timestamp::now(),
                tried_at: None,
                done: Some(Done {
                    assistant: source.assistant_message.clone(),
                    sequence,
                    witness,
                }),
            },
        )
    }

    /// The preference of this message is consumed.
    pub(crate) fn settle_directive(
        &self,
        dir: &File,
        record: &PersonalUiaRecord,
        user: &ItemId,
    ) -> Result<(), HostError> {
        change_turn(dir, record, user, |ledger| ledger.settle(user))
    }

    /// This message made its setting incomplete and waits for room.
    pub(crate) fn note_gap(
        &self,
        dir: &File,
        record: &PersonalUiaRecord,
        user: &ItemId,
    ) -> Result<(), HostError> {
        change_turn(dir, record, user, |ledger| {
            if let Some(index) = ledger.position(user) {
                ledger.turns[index].opened_gap = true;
            }
        })
    }
}

/// Only an approval makes a turn a source. An explicit preference is noted
/// without one, and then only to consume it.
fn note_turn(dir: &File, record: &PersonalUiaRecord, mut turn: Turn) -> Result<bool, HostError> {
    let wanted = |ledger: &Ledger| ledger.approval.is_some() || turn.slot.is_some();
    if !wanted(&storage::read::<Ledger>(dir, &record.instance)?) {
        return Ok(false);
    }
    let mut store = Transaction::<Ledger>::begin(dir, &record.instance)?;
    if !wanted(&store.data) {
        return Ok(false);
    }
    store.data.align(&record.canonical_session);
    turn.reflect = store.data.approval.is_some();
    store.data.put(turn);
    store.data.advance()?;
    store.save()?;
    Ok(true)
}

fn change_turn(
    dir: &File,
    record: &PersonalUiaRecord,
    user: &ItemId,
    edit: impl FnOnce(&mut Ledger),
) -> Result<(), HostError> {
    if storage::read::<Ledger>(dir, &record.instance)?
        .position(user)
        .is_none()
    {
        return Ok(());
    }
    let mut store = Transaction::<Ledger>::begin(dir, &record.instance)?;
    edit(&mut store.data);
    store.data.advance()?;
    store.save()
}

/// One device together with the exact instance mounted here.
struct Mounted {
    home: PathBuf,
    host: SessionHost,
    remote: PathBuf,
    instance: AssistantInstanceRef,
    directory: (u64, u64),
    target: Target,
}

impl Mounted {
    fn enter<T>(
        &self,
        effect: impl FnOnce(
            &File,
            &PersonalUiaCatalog,
            &PersonalUiaRecord,
            NonZeroU64,
        ) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.target
            .with_current_work_directory_at_live_epoch(|dir, catalog, record, epoch| {
                if self.target.remote_dir() != self.remote.as_path()
                    || epoch != self.instance.coordinator.epoch
                    || !self.host.admits_owner_epoch(epoch)
                    || record.instance != self.instance.key
                    || record.coordinator_node != self.instance.coordinator.node
                    || record.coordinator_key != self.instance.coordinator.key_fingerprint
                    || !record.is_active()
                    || !record.lifecycle.visible_at(epoch)
                    || !hosted_here(&self.home, record)
                    || harw_home::active_profile_name(&self.home) != self.target.profile_name()
                    || identity(dir)? != self.directory
                {
                    return Err(HostError::Revoked);
                }
                effect(dir, catalog, record, epoch)
            })
    }

    /// The exact Owner device of the approval. No other one replaces it.
    fn owns(&self, record: &PersonalUiaRecord, approval: &Approval) -> Result<(), HostError> {
        authority::require_owner(&self.target)?;
        let member = self.target.member();
        if member.device != approval.device || owner(record, member)? != approval.owner {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    /// Everything that filing and delivery need. They send nothing to a model,
    /// so the destination does not matter for them.
    fn authorized<T>(
        &self,
        approval: &Approval,
        effect: impl FnOnce(
            &File,
            &PersonalUiaCatalog,
            &PersonalUiaRecord,
            NonZeroU64,
        ) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.enter(|dir, catalog, record, epoch| {
            self.owns(record, approval)?;
            if !permits(dir, catalog, record) {
                return Err(HostError::Revoked);
            }
            effect(dir, catalog, record, epoch)
        })
    }
}

/// What the reserved request rests on. It is checked again directly before the
/// request and before its answer is taken.
struct Footing {
    approval: Approval,
    grant: (NonZeroU64, Timestamp),
    topics: Vec<Authorization>,
    job: WorkId,
}

impl Footing {
    fn stands(&self, mounted: &Mounted) -> Result<(), HostError> {
        mounted.authorized(&self.approval, |dir, _, record, _| {
            let ledger = storage::read::<Ledger>(dir, &record.instance)?;
            let reserved = ledger
                .run
                .as_ref()
                .is_some_and(|run| run.job == self.job && run.stage == Stage::Reserved);
            let grant = mounted.target.current_send_grant()?;
            let route = mounted.target.look_back_route(&mounted.home, dir, record)?;
            if ledger.approval.as_ref() != Some(&self.approval)
                || !reserved
                || (grant.revision, grant.expires_at) != self.grant
                || route.destination != self.approval.destination
            {
                return Err(HostError::Revoked);
            }
            for known in &self.topics {
                authority::with_evidence(
                    &mounted.home,
                    &mounted.target,
                    dir,
                    record,
                    &known.topic,
                    |input| {
                        (input.authorization == *known)
                            .then_some(())
                            .ok_or(HostError::Revoked)
                    },
                )?;
            }
            Ok(())
        })
    }
}

/// A verified result that no look back has read.
struct Finished {
    /// Names this revision of the result in the ledger.
    key: ContentDigest,
    trigger: WorkId,
    work: WorkId,
    at: Timestamp,
}

/// One numbered source of the request.
struct Entry {
    kind: &'static str,
    text: String,
    reference: Ref,
}

/// The selected sources and the rights they were read with.
struct Gathered {
    grant: (NonZeroU64, Timestamp),
    fields: Vec<(&'static str, u16)>,
    topics: Vec<Authorization>,
    entries: Vec<Entry>,
    /// Rows that the conversation does not confirm.
    unknown: Vec<ItemId>,
    /// Turns that did not fit.
    left_out: u64,
    read: Read,
}

impl Source {
    /// Called on a blocking thread for the currently mounted local instances.
    /// Without an approval and without a waiting preference it only reads.
    pub(crate) fn reflection_tick(
        home: &Path,
        host: &SessionHost,
        remote_dir: &Path,
        catalog: &PersonalUiaCatalog,
        instances: &[AssistantInstanceRef],
    ) -> Result<(), HostError> {
        let remote = open_private(remote_dir)?;
        let roster = load_profile(&remote)?;
        let root = open_private(&remote_dir.join(STORE))?;
        let profile = harw_home::active_profile_name(home);
        let jobs = JobStore::new(&harw_home::profile_dir(home, &profile).map_err(|_| invalid())?);
        let identity = identity(&remote)?;
        let mut failed = false;
        for instance in instances {
            if !host.admits_owner_epoch(instance.coordinator.epoch) {
                return Err(HostError::Revoked);
            }
            let pass = || -> Result<(), HostError> {
                let Some(record) = catalog
                    .read_for_coordinator(instance)?
                    .filter(PersonalUiaRecord::is_active)
                else {
                    return Ok(());
                };
                let slot = roster.slot(&instance.key).ok_or(HostError::Revoked)?;
                let source = Source {
                    home: home.to_owned(),
                    remote: remote_dir.to_owned(),
                    profile: profile.clone(),
                    identity,
                    instance: instance.clone(),
                    directory: Arc::new(slot.open_root(&root, &instance.key)?),
                };
                source.current()?;
                let relative = slot.relative_root(&instance.key)?;
                Pass {
                    host,
                    jobs: &jobs,
                    catalog,
                    instance_dir: &remote_dir.join(STORE).join(relative),
                    source: &source,
                    record: &record,
                }
                .run()
            };
            // Contention only delays a pass. The caller logs without details.
            if !matches!(pass(), Ok(()) | Err(HostError::Busy(_))) {
                failed = true;
            }
        }
        if failed { Err(invalid()) } else { Ok(()) }
    }
}

/// One pass over one instance.
struct Pass<'a> {
    host: &'a SessionHost,
    jobs: &'a JobStore,
    catalog: &'a PersonalUiaCatalog,
    instance_dir: &'a Path,
    source: &'a Source,
    record: &'a PersonalUiaRecord,
}

impl Pass<'_> {
    fn live(&self) -> bool {
        self.host
            .admits_owner_epoch(self.source.instance.coordinator.epoch)
    }

    fn read(&self) -> Result<Ledger, HostError> {
        storage::read(&self.source.directory, &self.record.instance)
    }

    /// Change the ledger under the live epoch. The caller holds no guard.
    fn change<T>(
        &self,
        edit: impl FnOnce(&mut Ledger) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let dir: &File = &self.source.directory;
        let mut store = Transaction::<Ledger>::begin(dir, &self.record.instance)?;
        let output = edit(&mut store.data)?;
        store.data.advance()?;
        self.host
            .with_live_catalog_epoch(self.source.instance.coordinator.epoch, || store.save())
            .ok_or_else(busy)??;
        Ok(output)
    }

    fn open(&self, device: &DeviceId) -> Result<Mounted, HostError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let Source {
            home,
            remote,
            instance,
            directory,
            ..
        } = self.source;
        let requested = instance.key.instance_id.as_str();
        let target = runtime
            .block_on(Target::open(home, device, Some(requested)))
            .map_err(|_| HostError::Revoked)?;
        Ok(Mounted {
            home: home.clone(),
            host: self.host.clone(),
            remote: remote.clone(),
            instance: instance.clone(),
            directory: identity(directory)?,
            target,
        })
    }

    fn run(&self) -> Result<(), HostError> {
        let preview = self.read()?;
        if preview.approval.is_none() && preview.turns.is_empty() {
            return Ok(());
        }
        let _worker = storage::exclusive(&self.source.directory, WORKER_LOCK)?;
        let session = &self.record.canonical_session;
        if preview
            .session
            .as_ref()
            .is_some_and(|known| known != session)
        {
            self.change(|ledger| {
                ledger.align(session);
                Ok(())
            })?;
        }
        // An unread preference and the look back do not wait for each other.
        let healed = self.heal(Timestamp::now());
        let looked = self.look(Timestamp::now());
        looked.and(healed)
    }

    /// Finish what a stop between a reply and its receipt left open. This does
    /// not depend on the approval.
    fn heal(&self, now: Timestamp) -> Result<(), HostError> {
        let due = self.read()?.unsettled(now);
        let policy = personal_uia_policy::current(self.catalog, self.record);
        if due.is_empty() || !policy.captures_memory() {
            return Ok(());
        }
        let rows = self.change(|ledger| {
            Ok(ledger
                .turns
                .iter_mut()
                .filter(|turn| due.contains(&turn.user))
                .map(|turn| {
                    turn.tried_at = Some(now);
                    turn.clone()
                })
                .collect::<Vec<Turn>>())
        })?;
        let wanted: HashSet<ItemId> = due.into_iter().collect();
        let lose = |user: &ItemId| {
            self.change(|ledger| {
                ledger.lose(user);
                Ok(())
            })
        };
        let mut devices: HashMap<DeviceId, Option<Mounted>> = HashMap::new();
        let mut found = None;
        for row in &rows {
            if !self.live() {
                return Err(HostError::Revoked);
            }
            // Its receipt can no longer be verified.
            if row.config_revision != self.record.config_revision {
                lose(&row.user)?;
                continue;
            }
            let old = now.duration_since(row.noted_at) >= GIVE_UP;
            let mounted = devices
                .entry(row.device.clone())
                .or_insert_with(|| self.open(&row.device).ok());
            let Some(mounted) = mounted else {
                if old {
                    lose(&row.user)?;
                }
                continue;
            };
            if found.is_none() {
                let turns = mounted.enter(|dir, _, record, _| {
                    if !may_remember(dir, &record.canonical_session) {
                        return Ok(None);
                    }
                    mounted
                        .target
                        .read_marked_turns(dir, record, &wanted)
                        .map(Some)
                });
                match turns {
                    // An excluded conversation teaches nothing.
                    Ok(None) => {
                        return self.change(|ledger| {
                            rows.iter().for_each(|row| ledger.lose(&row.user));
                            Ok(())
                        });
                    }
                    Ok(turns) => found = turns,
                    Err(error) if gone(&error) => continue,
                    Err(error) => return Err(error),
                }
            }
            let turn = found.iter().flatten().find(|turn| turn.user == row.user);
            let Some(turn) = turn else {
                if old {
                    lose(&row.user)?;
                }
                continue;
            };
            let same = turn.digest == row.digest
                && row.done.as_ref().is_none_or(|done| {
                    done.assistant == turn.assistant && done.sequence == turn.sequence
                });
            if !same {
                lose(&row.user)?;
                continue;
            }
            let done = match &row.done {
                Some(done) => done.clone(),
                None => match self.verify(mounted, row, &turn.assistant) {
                    Ok(done) => {
                        self.change(|ledger| {
                            ledger.complete(&row.user, done.clone());
                            Ok(())
                        })?;
                        done
                    }
                    Err(_) => {
                        if old {
                            lose(&row.user)?;
                        }
                        continue;
                    }
                },
            };
            if row.slot.is_none() {
                continue;
            }
            let closes = self.read()?.closes_gap(&row.user);
            let source = row.reference(&done);
            match mounted
                .target
                .replay_directive(&self.source.home, &source, &turn.asked, closes)
            {
                Ok(true) => self.change(|ledger| {
                    ledger.settle(&row.user);
                    Ok(())
                })?,
                // It waits for room or for another writer.
                Ok(false) | Err(HostError::Busy(_)) => {}
                Err(_) if old => lose(&row.user)?,
                Err(_) => {}
            }
        }
        Ok(())
    }

    fn verify(&self, mounted: &Mounted, row: &Turn, assistant: &ItemId) -> Result<Done, HostError> {
        mounted.enter(|_, catalog, record, _| {
            let receipt = read_persistent_uia_completed_receipt(
                catalog,
                record,
                &TranscriptStore::new(&mounted.target.instance_dir().join("transcripts")),
                mounted.target.member(),
                PersonalUiaReceiptRequest {
                    client_request_id: &row.request,
                    user_message: &row.user,
                    assistant_message: assistant,
                    text_digest: row.digest,
                },
            )?;
            Ok(Done {
                assistant: assistant.clone(),
                sequence: receipt.user_sequence(),
                witness: receipt.witness_digest(),
            })
        })
    }

    fn look(&self, now: Timestamp) -> Result<(), HostError> {
        let ledger = self.read()?;
        let Some(approval) = ledger.approval.clone() else {
            return Ok(());
        };
        let session = &self.record.canonical_session;
        if !may_remember(&self.source.directory, session) {
            if ledger.holds_memory() {
                // An unreadable head only keeps the cursor. The rows go anyway.
                let store = TranscriptStore::new(&self.instance_dir.join("transcripts"));
                let head = harw_session_store::head(&store, session)
                    .map(|head| head.next_sequence)
                    .unwrap_or(ledger.through);
                self.change(|ledger| {
                    ledger.forget();
                    ledger.through = ledger.through.max(head);
                    Ok(())
                })?;
            }
            return Ok(());
        }
        let policy = personal_uia_policy::current(self.catalog, self.record);
        let days = policy
            .stored
            .as_ref()
            .and_then(|stored| stored.settings.retention.memory_days)
            .unwrap_or(DEFAULT_RETENTION_DAYS);
        let oldest = now
            .checked_sub(SignedDuration::from_hours(i64::from(days) * 24))
            .map_err(|_| invalid())?;
        if ledger.outdated(oldest) {
            self.change(|ledger| {
                ledger.expire(oldest);
                Ok(())
            })?;
        }
        match ledger.run.as_ref().map(|run| (run.stage, run.job.clone())) {
            // This pass holds the worker lock, so the other one is gone. The
            // request may have been sent, so the day stays used.
            Some((Stage::Reserved, job)) => {
                return self.change(|ledger| {
                    ledger.finish(&job, Outcome::Interrupted, None);
                    Ok(())
                });
            }
            Some((Stage::Answered, job)) => return self.file(&approval, &job, now),
            _ => {}
        }
        if ledger
            .report
            .as_ref()
            .is_some_and(|report| !report.delivered && now < report.retry_until)
        {
            let mounted = match self.open(&approval.device) {
                Ok(mounted) => mounted,
                Err(_) => return Ok(()),
            };
            return self.deliver(&mounted, &approval);
        }
        if !permits(&self.source.directory, self.catalog, self.record) {
            return Ok(());
        }
        let Some(today) = due(&approval, ledger.run.as_ref(), now) else {
            return Ok(());
        };
        self.start(&approval, &ledger, today)
    }

    /// Verified results after the approval which were not looked at. A list
    /// that cannot be read gives none this time.
    fn finished(
        &self,
        ledger: &Ledger,
        approval: &Approval,
        member: &VerifiedUserMembership,
        grant: &PersonalUiaGrantState,
    ) -> Result<Vec<Finished>, HostError> {
        if !grant
            .capabilities
            .contains(&AssistantCapability::ObserveActivity)
        {
            return Ok(Vec::new());
        }
        let input = WorkSources {
            source: self.source,
            record: self.record,
            member,
            grant_revision: grant.revision,
            grant_expires_at: grant.expires_at,
            instance_dir: self.instance_dir,
            jobs: self.jobs,
            new_work_paused: None,
        };
        let Ok(collected) = list::collect(&input, Timestamp::now(), &|| self.live()) else {
            return Ok(Vec::new());
        };
        let mut rows = Vec::new();
        for item in collected.items {
            if item.row.state != AssistantWorkState::Completed || item.row.updated_at < approval.at
            {
                continue;
            }
            let WorkTarget::Cycle { trigger, job } = item.target else {
                continue;
            };
            let key = digest(&(
                "harw.personal-uia.look-back-work/v1",
                &item.row.work,
                item.row.revision,
            ))?;
            if !ledger.works.contains(&key) {
                rows.push(Finished {
                    key,
                    trigger,
                    work: job,
                    at: item.row.updated_at,
                });
            }
        }
        rows.sort_by_key(|row| row.at);
        let excess = rows.len().saturating_sub(MAX_REQUEST_WORKS);
        rows.drain(..excess);
        Ok(rows)
    }

    fn start(
        &self,
        approval: &Approval,
        ledger: &Ledger,
        today: civil::Date,
    ) -> Result<(), HostError> {
        let writers = notices::authorized_writers(self.source, self.record)?;
        let Some((member, grant)) = writers
            .iter()
            .find(|(member, _)| member.device == approval.device)
        else {
            return Ok(());
        };
        if owner(self.record, member)? != approval.owner {
            return Ok(());
        }
        let turns = ledger.fresh();
        let works = self.finished(ledger, approval, member, grant)?;
        // A changed topic alone is no reason. Nothing new leaves the day free.
        if turns.is_empty() && works.is_empty() {
            return Ok(());
        }
        let state = source_state(&turns, &works)?;
        if ledger.last_state == Some(state) {
            return Ok(());
        }
        let Ok(mounted) = self.open(&approval.device).map(Arc::new) else {
            return Ok(());
        };
        let gathered = mounted.authorized(approval, |dir, catalog, record, _| {
            gather(&mounted, (dir, catalog, record), approval, &turns, &works)
        });
        let gathered = match gathered {
            Ok(gathered) => gathered,
            Err(error) if gone(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        if !gathered.unknown.is_empty() {
            // The next pass starts again without these rows.
            return self.change(|ledger| {
                gathered.unknown.iter().for_each(|user| ledger.lose(user));
                Ok(())
            });
        }
        if gathered.entries.len() == gathered.topics.len() {
            // No result could be verified. Wait for something new.
            return self.change(|ledger| {
                ledger.last_state = Some(state);
                Ok(())
            });
        }
        self.attempt(&mounted, approval, today, state, gathered)
    }

    /// Reserve the day and ask once. The caller found `gathered` just now.
    fn attempt(
        &self,
        mounted: &Arc<Mounted>,
        approval: &Approval,
        today: civil::Date,
        state: ContentDigest,
        gathered: Gathered,
    ) -> Result<(), HostError> {
        let Gathered {
            grant,
            fields,
            topics,
            entries,
            left_out,
            read,
            ..
        } = gathered;
        let demand = Demand {
            model_calls: Bound::Known(1),
            tokens: Bound::Unknown,
            cost_micro_usd: Bound::Unknown,
            wall_seconds: Bound::Known(WALL_SECS),
            wakes: Bound::Known(1),
            ..Demand::default()
        };
        // The state never repeats, so it names the attempt before its job does.
        let decision = mounted.authorized(approval, |dir, catalog, record, _| {
            Budget::of(mounted.target.remote_dir(), dir, catalog, record)?.reserve(
                &format!("look-back-{state}"),
                &demand,
                Want::Observe,
            )
        });
        let budget = match decision {
            Ok(Decision::Unmetered) => None,
            Ok(Decision::Granted(reservation)) => Some(reservation),
            Ok(Decision::Waiting(reason)) => {
                tracing::debug!(%reason, "the look back waits");
                return Ok(());
            }
            Err(error) if gone(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        let admitted = mounted.authorized(approval, |dir, _, record, _| {
            let job = mounted.target.admit_look_back(record, state)?;
            let save = || -> Result<(), HostError> {
                let mut store = Transaction::<Ledger>::begin(dir, &record.instance)?;
                if store.data.approval.as_ref() != Some(approval)
                    || due(approval, store.data.run.as_ref(), Timestamp::now()) != Some(today)
                {
                    return Err(HostError::Revoked);
                }
                store
                    .data
                    .reserve(today, job.id().clone(), state, Timestamp::now());
                store.data.advance()?;
                store.save()
            };
            match save() {
                Ok(()) => Ok(job),
                Err(error) => {
                    let _ = job.complete(&mounted.target, Err("reservation unavailable"));
                    Err(error)
                }
            }
        });
        let job = match admitted {
            Ok(job) => job,
            Err(error) => {
                if let Some(budget) = budget {
                    budget.release();
                }
                return if gone(&error) { Ok(()) } else { Err(error) };
            }
        };
        let id = job.id().clone();
        let footing = Footing {
            approval: approval.clone(),
            grant,
            topics,
            job: id.clone(),
        };
        let current: Arc<dyn Fn() -> bool + Send + Sync> = {
            let (mounted, job) = (Arc::clone(mounted), job.clone());
            Arc::new(move || job.running(&mounted.target) && footing.stands(&mounted).is_ok())
        };
        let sources: Vec<(&str, String)> = entries
            .iter()
            .map(|entry| (entry.kind, entry.text.clone()))
            .collect();
        // No lock is held from here until the answer.
        let started = Instant::now();
        let model = mounted.target.look_back_model(
            &mounted.home,
            approval.destination,
            Arc::clone(&current),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let reply = match (model, runtime) {
            (Ok(model), Ok(runtime)) => Some(runtime.block_on(
                PersonalUiaComposer::compose_personal_look_back(
                    model,
                    &sources,
                    &fields,
                    Arc::clone(&current),
                ),
            )),
            _ => None,
        };
        let sent = reply.as_ref().is_some_and(|reply| reply.sent);
        let tokens = reply.as_ref().and_then(|reply| reply.tokens);
        close_budget(budget, sent, started, tokens);
        let answered = reply.as_ref().is_some_and(|reply| reply.answered);
        let answer = reply.and_then(|reply| reply.value);
        let ended = match answer {
            _ if !sent => Err(Outcome::NotSent),
            _ if !answered => Err(Outcome::Uncertain),
            Some(answer) if answer.summary.as_deref().is_none_or(clean) => Ok(answer),
            // An answer that came after a withdrawal is not a bad one.
            None if !current() => Err(Outcome::Interrupted),
            _ => Err(Outcome::Refused),
        };
        let answer = match ended {
            Ok(answer) => answer,
            Err(outcome) => {
                complete_job(job.complete(&mounted.target, Err(outcome.reason())));
                return self.change(|ledger| {
                    ledger.finish(&id, outcome, tokens);
                    Ok(())
                });
            }
        };
        let mut dropped = BTreeMap::new();
        if let Some(count) = u32::try_from(answer.dropped)
            .ok()
            .filter(|count| *count > 0)
        {
            dropped.insert(Dropped::Invalid, count);
        }
        let named = |numbers: &[usize]| -> Vec<Ref> {
            numbers
                .iter()
                .filter_map(|number| entries.get(number.checked_sub(1)?))
                .map(|entry| entry.reference.clone())
                .collect()
        };
        let mut candidates = Vec::new();
        for candidate in answer.candidates {
            if clean(&candidate.text) {
                candidates.push(Proposal {
                    kind: candidate.kind.to_owned(),
                    field: candidate.field,
                    text: candidate.text,
                    sources: named(&candidate.sources),
                    filed: None,
                });
            } else {
                *dropped.entry(Dropped::Screened).or_insert(0) += 1;
            }
        }
        let count = u8::try_from(candidates.len()).map_err(|_| invalid())?;
        let at = Timestamp::now();
        let report = (answer.summary.is_some() || !candidates.is_empty()).then_some(Report {
            id: WorkId::try_from_str(format!("look-back-{}", id.as_str()))
                .map_err(|_| invalid())?,
            at,
            sources: named(&answer.sources),
            summary: answer.summary,
            candidates,
            left_out,
            text: None,
            retry_until: at.checked_add(DELIVERY).map_err(|_| invalid())?,
            delivered: false,
        });
        let reported = report.is_some();
        // The same checks as before the request, directly before the change.
        let stored = if current() {
            self.change(|ledger| {
                if ledger.approval.as_ref() != Some(approval) {
                    return Err(HostError::Revoked);
                }
                ledger.accept(&id, read, report, dropped, tokens)
            })
        } else {
            Err(HostError::Revoked)
        };
        let result = match &stored {
            Ok(()) => Ok(count),
            Err(_) => Err(Outcome::Interrupted.reason()),
        };
        complete_job(job.complete(&mounted.target, result));
        match stored {
            Ok(()) if reported => self.file_with(mounted, approval, &id),
            Ok(()) => Ok(()),
            Err(error) => {
                self.change(|ledger| {
                    ledger.finish(&id, Outcome::Interrupted, tokens);
                    Ok(())
                })?;
                if gone(&error) { Ok(()) } else { Err(error) }
            }
        }
    }

    /// Continue with a stored answer after a stop.
    fn file(&self, approval: &Approval, job: &WorkId, now: Timestamp) -> Result<(), HostError> {
        let waiting = self
            .read()?
            .report
            .is_some_and(|report| now < report.retry_until);
        if !waiting {
            return self.change(|ledger| {
                ledger.finish(job, Outcome::Interrupted, None);
                ledger.report = None;
                Ok(())
            });
        }
        match self.open(&approval.device) {
            Ok(mounted) => self.file_with(&mounted, approval, job),
            Err(_) => Ok(()),
        }
    }

    /// File every proposal, fix the text and deliver it. Each step may be
    /// repeated, because it finds what it already did.
    fn file_with(
        &self,
        mounted: &Mounted,
        approval: &Approval,
        job: &WorkId,
    ) -> Result<(), HostError> {
        let Some(mut report) = self.read()?.report else {
            return Ok(());
        };
        let (mut kept, mut dropped) = (Vec::new(), Vec::new());
        for mut proposal in std::mem::take(&mut report.candidates) {
            match self.place(mounted, approval, report.at, &proposal) {
                Ok(Ok(filed)) => {
                    proposal.filed = Some(filed);
                    kept.push(proposal);
                }
                Ok(Err(reason)) => dropped.push(reason),
                // The authority does not fit now. The report waits for it.
                Err(error) if gone(&error) => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        report.candidates = kept;
        let shown = report.summary.is_some() || !report.candidates.is_empty();
        if shown {
            let zone = TimeZone::get(&approval.zone).unwrap_or(TimeZone::UTC);
            report.text = Some(report_text(language(&self.source.home), &zone, &report));
        }
        self.change(|ledger| {
            if ledger.run.as_ref().is_none_or(|run| &run.job != job) {
                return Err(HostError::Revoked);
            }
            ledger.filed(shown.then_some(report), dropped);
            Ok(())
        })?;
        if shown {
            self.deliver(mounted, approval)
        } else {
            Ok(())
        }
    }

    /// Check one proposal again and file it. The inner result says whether it
    /// waits for the owner's decision, or why it is left out.
    fn place(
        &self,
        mounted: &Mounted,
        approval: &Approval,
        at: Timestamp,
        proposal: &Proposal,
    ) -> Result<Result<bool, Dropped>, HostError> {
        mounted.authorized(approval, |_, _, _, _| Ok(()))?;
        for source in &proposal.sources {
            if !stands(mounted, approval, source)? {
                return Ok(Err(Dropped::SourceGone));
            }
        }
        let topics: Vec<Topic> = proposal.sources.iter().filter_map(Ref::topic).collect();
        match (proposal.kind.as_str(), proposal.field.as_deref()) {
            (NOTE, Some(field)) => {
                // A note has no source type for a remembered topic.
                if !topics.is_empty() {
                    return Ok(Err(Dropped::Unsupported));
                }
                let (mut turns, mut works) = (Vec::new(), Vec::new());
                for source in &proposal.sources {
                    match source {
                        Ref::Turn { user, witness, .. } => turns.push((user.clone(), *witness)),
                        Ref::Work { work, receipt, .. } => works.push((work.clone(), *receipt)),
                        Ref::Topic { .. } => {}
                    }
                }
                let outcome = mounted.target.propose_reflected(
                    &mounted.home,
                    field,
                    &proposal.text,
                    &turns,
                    &works,
                    at,
                )?;
                Ok(match outcome {
                    "proposed" => Ok(true),
                    "duplicate" => Err(Dropped::Duplicate),
                    "no_room" => Err(Dropped::NoRoom),
                    "field_closed" => Err(Dropped::FieldClosed),
                    "screened" => Err(Dropped::Screened),
                    _ => Err(Dropped::Unsupported),
                })
            }
            (kind @ (SUGGESTION | CONNECTION), None) => {
                let pair = match (kind, topics.as_slice()) {
                    (SUGGESTION, [first, ..]) => Some((first, None)),
                    (CONNECTION, [first, second]) if first != second => Some((first, Some(second))),
                    _ => None,
                };
                if let Some((first, second)) = pair {
                    // The opening is optional. The proposal stays in the report.
                    match self.offer(mounted, approval, first, second) {
                        Err(error @ HostError::Busy(_)) => return Err(error),
                        Err(_) => tracing::debug!("a look back offered no opening"),
                        Ok(()) => {}
                    }
                }
                Ok(Ok(false))
            }
            // A remembered topic would lose its origin in a new fact.
            ("memory", None) if topics.is_empty() => {
                let sources: Vec<ContentDigest> = proposal
                    .sources
                    .iter()
                    .map(|source| match source {
                        Ref::Turn { witness, .. } => *witness,
                        Ref::Work { receipt, .. } => *receipt,
                        Ref::Topic { digest, .. } => *digest,
                    })
                    .collect();
                let kept = mounted.authorized(approval, |directory, catalog, record, epoch| {
                    keep_finding(&Finding {
                        home: &mounted.home,
                        target: &mounted.target,
                        directory,
                        catalog,
                        record,
                        epoch,
                        text: &proposal.text,
                        sources: &sources,
                    })
                });
                match kept {
                    Err(error @ HostError::Busy(_)) => return Err(error),
                    Err(_) => tracing::debug!("a look back kept no memory suggestion"),
                    // The proposal stays in the report either way.
                    Ok(_) => {}
                }
                Ok(Ok(false))
            }
            (_, None) => match draft(proposal, &approval.zone) {
                Some(draft) => self.propose(mounted, approval, proposal, draft),
                None => Ok(Ok(false)),
            },
            _ => Ok(Err(Dropped::Unsupported)),
        }
    }

    /// Let a proposal wait among those of the conversation. It starts nothing.
    /// A repeated pass finds the same row, because its source, its text and
    /// its digest come from the stored report.
    fn propose(
        &self,
        mounted: &Mounted,
        approval: &Approval,
        proposal: &Proposal,
        draft: Draft,
    ) -> Result<Result<bool, Dropped>, HostError> {
        // A refusal of the list must not look like a withdrawn right, so it
        // stays inside.
        let filed = mounted.authorized(approval, |dir, _, record, _| {
            let key = &record.instance;
            Ok(origin(key, proposal).and_then(|(source, digest)| {
                personal_uia_intents::file(dir, key, &source, draft, digest, || self.live())
            }))
        })?;
        match filed {
            Ok(Filed::Waiting(_)) => Ok(Ok(true)),
            // The owner has already decided about exactly this one.
            Ok(Filed::Decided(_)) => Ok(Err(Dropped::Duplicate)),
            Ok(Filed::Full) => Ok(Ok(false)),
            Err(error @ HostError::Busy(_)) => Err(error),
            Err(_) => {
                tracing::debug!("a look back filed no proposal");
                Ok(Ok(false))
            }
        }
    }

    /// Offer an opening on the ordinary path. Only its reason is stored, never
    /// the text of the look back. The contact policy decides alone. Locks are
    /// taken in the order partner, evidence, outbox.
    fn offer(
        &self,
        mounted: &Mounted,
        approval: &Approval,
        first: &Topic,
        second: Option<&Topic>,
    ) -> Result<(), HostError> {
        let (home, target) = (mounted.home.as_path(), &mounted.target);
        mounted.authorized(approval, |dir, catalog, record, _| {
            let policy = personal_uia_policy::current(catalog, record);
            let outbox = storage::read::<Outbox>(dir, &record.instance)?;
            let allowed = open_topics(&outbox, &policy, approval)?;
            let row = |topic: &Topic| {
                let found = allowed.iter().copied().find(|row| &row.topic == topic);
                found.ok_or(HostError::Revoked)
            };
            let first = row(first)?;
            if let Some(second) = second
                && kinds::pairs(&outbox, first, &[row(second)?]).is_empty()
            {
                return Ok(());
            }
            let partner = second
                .map(|topic| kinds::partner(home, target, dir, record, topic))
                .transpose()?;
            authority::with_evidence(home, target, dir, record, &first.topic, |input| {
                let auth = &input.authorization;
                let (basis, until) = match partner {
                    None => (Basis::Suggestion {}, auth.expires_at),
                    Some(partner) => (
                        Basis::Connection {
                            other: partner.topic,
                            fact_revision: partner.fact_revision,
                            fact_digest: partner.fact_digest,
                            fact_grant_revision: partner.fact_grant_revision,
                        },
                        partner.until.min(auth.expires_at),
                    ),
                };
                let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
                if !store.data.open_to(basis.kind()) {
                    return Ok(());
                }
                let end = authority::partner_stands(home, target, dir, record, auth, &basis)?;
                let until = end.map_or(until, |end| until.min(end));
                let horizon =
                    self.host
                        .inspect_persistent_uia_interaction(&AssistantInteractionCheck {
                            instance: &mounted.instance,
                            record: target.record(),
                            member: target.member(),
                            grant_revision: auth.send_revision,
                            grant_expiry: auth.send_expires_at,
                            occurrence: basis.occurrence(auth)?,
                        })?;
                let now = Timestamp::now();
                let candidate = store.data.candidate_for(auth, &basis, until, now)?;
                driver::propose(&mut store, &candidate, &basis, &input, &horizon, now).map(drop)
            })
        })
    }

    /// The guard order of the work entries. The ledger is not held, because
    /// the inbox is another journal.
    fn deliver(&self, mounted: &Mounted, approval: &Approval) -> Result<(), HostError> {
        let Some(report) = self.read()?.report.filter(|report| !report.delivered) else {
            return Ok(());
        };
        let Some(text) = report.text.as_deref() else {
            return Ok(());
        };
        let target = &mounted.target;
        let written = mounted.authorized(approval, |dir, _, record, epoch| {
            require_local_writer(target)?;
            let grant = target.current_send_grant()?;
            target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
                let writer = Writer {
                    dir,
                    record,
                    member: target.member(),
                    grant_revision: grant.revision,
                    due: None,
                    created_at: report.at,
                    retry_until: report.retry_until,
                };
                enter(&writer, &report.id, text)
            })
        });
        match written {
            Ok(()) => self.change(|ledger| {
                if let Some(stored) = &mut ledger.report
                    && stored.id == report.id
                {
                    stored.delivered = true;
                }
                Ok(())
            }),
            Err(error) if gone(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Enter the report into the inbox once. An earlier try may have entered it
/// under another grant, and the owner may have withdrawn it since. A refusal
/// without such an entry stays one, for example after the clock was set back.
fn enter(writer: &Writer<'_>, id: &WorkId, text: &str) -> Result<(), HostError> {
    let shown_until = writer
        .created_at
        .checked_add(SHOWN)
        .map_err(|_| invalid())?;
    let entered = notices::enqueue(
        writer,
        AssistantNoticeKind::Briefing,
        id,
        None,
        text,
        Some(shown_until),
    );
    match entered {
        Err(HostError::Revoked) if notices::reported(writer.dir, &writer.record.instance, id)? => {
            Ok(())
        }
        other => other,
    }
}

/// The report is stored or the run has ended either way.
fn complete_job(result: Result<(), HostError>) {
    if result.is_err() {
        tracing::debug!("the job of a look back was not closed");
    }
}

fn close_budget(budget: Option<Reservation>, sent: bool, started: Instant, tokens: Option<u64>) {
    match budget {
        Some(budget) if sent => budget.settle(Usage {
            model_calls: Some(1),
            wakes: Some(1),
            wall_seconds: Some(started.elapsed().as_secs().max(1)),
            tokens,
            ..Usage::default()
        }),
        Some(budget) => budget.release(),
        None => {}
    }
}

/// Names exactly the turns and results that would be a reason for a run.
fn source_state(turns: &[Turn], works: &[Finished]) -> Result<ContentDigest, HostError> {
    let turns: Vec<_> = turns.iter().map(|turn| (&turn.user, turn.digest)).collect();
    let works: Vec<_> = works.iter().map(|row| row.key).collect();
    digest(&("harw.personal-uia.look-back/v1", turns, works))
}

/// The standing topics of the approving device that may be used now.
fn open_topics<'a>(
    outbox: &'a Outbox,
    policy: &EffectivePolicy,
    approval: &Approval,
) -> Result<Vec<&'a AllowedTopic>, HostError> {
    let mut rows = Vec::new();
    for row in outbox.standing.iter().flat_map(|rule| &rule.topics) {
        if row.device == approval.device
            && row.owner == approval.owner
            && !outbox.muted.contains(&row.topic.key()?)
            && allows(policy, &row.topic)
        {
            rows.push(row);
        }
    }
    Ok(rows)
}

impl Ref {
    fn topic(&self) -> Option<Topic> {
        match self {
            Self::Topic { space, fact, .. } => Some(Topic {
                space: space.clone(),
                fact: fact.clone(),
            }),
            Self::Turn { .. } | Self::Work { .. } => None,
        }
    }
}

/// What the owner would decide about this proposal. None stays only in the
/// report. The answer has no field for a time or an address, so a reminder
/// and a research always ask for it. A remembered topic would lose its scope
/// and its origin here.
fn draft(proposal: &Proposal, zone: &str) -> Option<Draft> {
    if proposal
        .sources
        .iter()
        .any(|source| matches!(source, Ref::Topic { .. }))
    {
        return None;
    }
    let text = proposal.text.clone();
    let (body, question) = match proposal.kind.as_str() {
        REMINDER => (
            AssistantIntentBody::Remind {
                text,
                due_at: None,
                time_zone: zone.to_owned(),
                repeat: None,
            },
            Some(AssistantIntentQuestion::Time),
        ),
        RESEARCH => (
            AssistantIntentBody::Research {
                topic: text,
                url: None,
                due_at: None,
                time_zone: zone.to_owned(),
                repeat: None,
            },
            Some(AssistantIntentQuestion::Source),
        ),
        FOLLOW_UP => (AssistantIntentBody::Note { text }, None),
        _ => return None,
    };
    Some(Draft {
        body,
        question,
        candidates: Vec::new(),
    })
}

/// The first cited message of the owner with its digest. Without one the cited
/// sources together name the proposal.
fn origin(
    key: &AssistantInstanceKey,
    proposal: &Proposal,
) -> Result<(ItemId, ContentDigest), HostError> {
    let message = proposal.sources.iter().find_map(|source| match source {
        Ref::Turn {
            user,
            digest: Some(digest),
            ..
        } => Some((user.clone(), *digest)),
        _ => None,
    });
    if let Some(message) = message {
        return Ok(message);
    }
    let domain = "harw.personal-uia.look-back-proposal/v1";
    let source = personal_uia_intents::source_of(domain, key, &proposal.sources)?;
    Ok((source, ContentDigest::of(proposal.text.as_bytes())))
}

/// Whether a cited source is still what the model read. A turn never changes,
/// and the caller has checked that its conversation may be remembered.
fn stands(mounted: &Mounted, approval: &Approval, source: &Ref) -> Result<bool, HostError> {
    let found = mounted.authorized(approval, |dir, _, record, _| match source {
        Ref::Turn { .. } => Ok(true),
        Ref::Work {
            trigger,
            work,
            receipt,
            ..
        } => {
            let (body, result) = reviewed_cycle(&mounted.home, &mounted.target, trigger, work)?;
            Ok(result.requires_owner_acceptance && ContentDigest::of(body.as_bytes()) == *receipt)
        }
        Ref::Topic {
            space,
            fact,
            revision,
            digest,
        } => {
            let topic = Topic {
                space: space.clone(),
                fact: fact.clone(),
            };
            authority::with_evidence(
                &mounted.home,
                &mounted.target,
                dir,
                record,
                &topic,
                |input| {
                    let auth = input.authorization;
                    Ok(auth.fact_revision == *revision && auth.fact_digest == *digest)
                },
            )
        }
    });
    match found {
        Err(error @ HostError::Busy(_)) => Err(error),
        found => Ok(found.unwrap_or(false)),
    }
}

/// Read the sources for one request. The caller holds the instance and has
/// checked the approving device and the choice for this conversation.
fn gather(
    mounted: &Mounted,
    (dir, catalog, record): (&File, &PersonalUiaCatalog, &PersonalUiaRecord),
    approval: &Approval,
    turns: &[Turn],
    works: &[Finished],
) -> Result<Gathered, HostError> {
    let (home, target) = (mounted.home.as_path(), &mounted.target);
    let grant = target.current_send_grant()?;
    let route = target.look_back_route(home, dir, record)?;
    if route.destination != approval.destination {
        return Err(HostError::Revoked);
    }
    let mut entries = Vec::new();
    let mut topics = Vec::new();
    if approval.topics {
        let policy = personal_uia_policy::current(catalog, record);
        let outbox = storage::read::<Outbox>(dir, &record.instance)?;
        for row in open_topics(&outbox, &policy, approval)? {
            if topics.len() == MAX_REQUEST_TOPICS {
                break;
            }
            let read = authority::with_evidence(home, target, dir, record, &row.topic, |input| {
                let text = quoted(input.text, TOPIC_BYTES);
                Ok((input.authorization, text))
            });
            let (auth, text) = match read {
                Ok(read) => read,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(error),
            };
            // A fact was released only to the assistant's own processor.
            if auth.processor != route.processor || text.is_empty() {
                continue;
            }
            entries.push(Entry {
                kind: "remembered_topic",
                text,
                reference: Ref::Topic {
                    space: auth.topic.space.clone(),
                    fact: auth.topic.fact.clone(),
                    revision: auth.fact_revision,
                    digest: auth.fact_digest,
                },
            });
            topics.push(auth);
        }
    }

    let mut dated = Vec::new();
    let mut read_works = Vec::new();
    for row in works {
        let checked = reviewed_cycle(home, target, &row.trigger, &row.work);
        let (body, result) = match checked {
            Ok(checked) => checked,
            Err(error @ HostError::Busy(_)) => return Err(error),
            Err(_) => continue,
        };
        if !result.requires_owner_acceptance {
            continue;
        }
        read_works.push(row.key);
        dated.push((
            row.at,
            Entry {
                kind: "verified_result",
                text: body.trim().to_owned(),
                reference: Ref::Work {
                    trigger: row.trigger.clone(),
                    work: row.work.clone(),
                    receipt: ContentDigest::of(body.as_bytes()),
                    at: row.at,
                },
            },
        ));
    }

    let wanted = turns.iter().map(|turn| turn.user.clone()).collect();
    let found = target.read_marked_turns(dir, record, &wanted)?;
    let mut room = entries
        .iter()
        .chain(dated.iter().map(|(_, entry)| entry))
        .fold(MAX_REQUEST_BYTES, |room, entry| {
            room.saturating_sub(weight(&entry.text))
        });
    let mut unknown = Vec::new();
    let mut read_turns = Vec::new();
    let mut full = false;
    let mut left_out = 0;
    for turn in turns.iter().rev() {
        let pair = turn.done.as_ref().and_then(|done| {
            found
                .iter()
                .find(|pair| {
                    pair.user == turn.user
                        && pair.digest == turn.digest
                        && pair.assistant == done.assistant
                        && pair.sequence == done.sequence
                })
                .map(|pair| (done, pair))
        });
        let Some((done, pair)) = pair else {
            unknown.push(turn.user.clone());
            continue;
        };
        let text = format!(
            "owner: {}\nassistant: {}",
            quoted(&pair.asked, ASKED_BYTES),
            quoted(&pair.answered, ANSWERED_BYTES)
        );
        let size = weight(&text);
        full |= read_turns.len() == MAX_REQUEST_TURNS || size > room;
        if full {
            left_out += 1;
            continue;
        }
        room -= size;
        read_turns.push((pair.recorded_at, turn, done.sequence));
        dated.push((
            pair.recorded_at,
            Entry {
                kind: "conversation",
                text,
                reference: Ref::Turn {
                    user: turn.user.clone(),
                    at: pair.recorded_at,
                    witness: done.witness,
                    digest: Some(turn.digest),
                },
            },
        ));
    }
    dated.sort_by_key(|(at, _)| *at);
    entries.extend(dated.into_iter().map(|(_, entry)| entry));
    read_turns.reverse();
    let through = turns
        .iter()
        .filter_map(Turn::sequence)
        .max()
        .map_or(0, |last| last.saturating_add(1));
    Ok(Gathered {
        grant: (grant.revision, grant.expires_at),
        fields: target.reflection_fields(home, dir, record)?,
        topics,
        entries,
        unknown,
        left_out,
        read: Read {
            through,
            turns: read_turns.len() as u64,
            works: read_works,
            episodes: episodes(&read_turns)?,
        },
    })
}

/// The size of a text inside the request, with its escapes.
fn weight(text: &str) -> usize {
    serde_json::to_string(text).map_or(usize::MAX, |text| text.len().saturating_add(64))
}

fn episodes(turns: &[(Timestamp, &Turn, u64)]) -> Result<Vec<Episode>, HostError> {
    let times: Vec<Timestamp> = turns.iter().map(|(at, ..)| *at).collect();
    let mut rows = Vec::new();
    for range in Target::group_turns(&times) {
        let part = turns.get(range).unwrap_or_default();
        let (Some((started_at, first, first_sequence)), Some((ended_at, last, last_sequence))) =
            (part.first(), part.last())
        else {
            continue;
        };
        let pairs: Vec<_> = part
            .iter()
            .map(|(_, turn, _)| (&turn.user, turn.digest))
            .collect();
        rows.push(Episode {
            first: first.user.clone(),
            last: last.user.clone(),
            first_sequence: *first_sequence,
            last_sequence: *last_sequence,
            started_at: *started_at,
            ended_at: *ended_at,
            turns: u16::try_from(part.len()).map_err(|_| invalid())?,
            digest: digest(&("harw.personal-uia.episode/v1", pairs))?,
        });
    }
    Ok(rows)
}

/// Shorter versions of a report, tried in this order until one fits. Each
/// names the longest summary, proposal and list of sources.
const FORMS: [(usize, usize, usize); 5] = [
    (usize::MAX, usize::MAX, 6),
    (usize::MAX, 480, 4),
    (900, 240, 3),
    (600, 160, 2),
    (400, 120, 1),
];

/// The owner reads this as one entry of the inbox. A source is a time and a
/// type, never an ID or a quote.
fn report_text(language: UiLanguage, zone: &TimeZone, report: &Report) -> String {
    let mut text = String::new();
    for form in FORMS {
        text = render(language, zone, report, form);
        if text.len() <= MAX_REPORT_BYTES {
            return text;
        }
    }
    cut(&text, MAX_REPORT_BYTES).to_owned()
}

fn render(
    language: UiLanguage,
    zone: &TimeZone,
    report: &Report,
    (summary, proposal, sources): (usize, usize, usize),
) -> String {
    let date = report.at.to_zoned(zone.clone()).date().to_string();
    let list = |refs: &[Ref]| {
        tr_args_for(
            language,
            "uia_notices.reflection_sources",
            "Sources: {sources}",
            &[("sources", &source_list(language, zone, refs, sources))],
        )
    };
    let mut lines = vec![tr_args_for(
        language,
        "uia_notices.reflection_title",
        "Look back of {date}",
        &[("date", &date)],
    )];
    if let Some(text) = &report.summary {
        lines.push(shown(text, summary));
        lines.push(list(&report.sources));
    }
    if !report.candidates.is_empty() {
        lines.push(String::new());
        lines.push(tr_for(language, "uia_notices.reflection_proposals", "Proposals").to_owned());
    }
    for (index, row) in report.candidates.iter().enumerate() {
        let kind = kind_name(language, &row.kind);
        lines.push(format!(
            "{}. {kind}: {}",
            index + 1,
            shown(&row.text, proposal)
        ));
        lines.push(list(&row.sources));
        if row.filed == Some(true) && matches!(row.kind.as_str(), REMINDER | RESEARCH | FOLLOW_UP) {
            lines.push(
                tr_for(
                    language,
                    "uia_notices.reflection_filed",
                    "Waits among the suggestions for your decision.",
                )
                .to_owned(),
            );
        }
    }
    lines.push(String::new());
    if report.left_out > 0 {
        lines.push(tr_args_for(
            language,
            "uia_notices.reflection_left_out",
            "Older messages that did not fit: {count}",
            &[("count", &report.left_out.to_string())],
        ));
    }
    lines.push(
        tr_for(
            language,
            "uia_notices.reflection_closing",
            "Nothing was saved or started. Proposed notes wait for your review.",
        )
        .to_owned(),
    );
    lines.join("\n")
}

/// One line without characters that the inbox refuses.
fn shown(text: &str, limit: usize) -> String {
    let line: String = text
        .chars()
        .map(|ch| {
            let hidden = ch.is_control()
                || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}');
            if hidden { ' ' } else { ch }
        })
        .collect();
    let line = line.trim();
    if line.len() <= limit {
        return line.to_owned();
    }
    format!("{}…", cut(line, limit).trim_end())
}

fn kind_name(language: UiLanguage, kind: &str) -> &'static str {
    let (key, english) = match kind {
        NOTE => ("uia_notices.reflection_kind_note", "Note"),
        "memory" => ("uia_notices.reflection_kind_memory", "Worth remembering"),
        FOLLOW_UP => ("uia_notices.reflection_kind_follow_up", "Open thread"),
        CONNECTION => (
            "uia_notices.reflection_kind_connection",
            "Possible connection",
        ),
        REMINDER => ("uia_notices.reflection_kind_reminder", "Possible reminder"),
        RESEARCH => ("uia_notices.reflection_kind_research", "Possible research"),
        _ => ("uia_notices.reflection_kind_suggestion", "Suggestion"),
    };
    tr_for(language, key, english)
}

fn source_list(language: UiLanguage, zone: &TimeZone, refs: &[Ref], limit: usize) -> String {
    let time = |at: &Timestamp| {
        at.to_zoned(zone.clone())
            .strftime("%Y-%m-%d %H:%M")
            .to_string()
    };
    let mut names: Vec<String> = Vec::new();
    for source in refs {
        let name = match source {
            Ref::Turn { at, .. } => tr_args_for(
                language,
                "uia_notices.reflection_source_turn",
                "conversation {time}",
                &[("time", &time(at))],
            ),
            Ref::Work { at, .. } => tr_args_for(
                language,
                "uia_notices.reflection_source_work",
                "verified result {time}",
                &[("time", &time(at))],
            ),
            Ref::Topic { .. } => tr_for(
                language,
                "uia_notices.reflection_source_topic",
                "remembered topic",
            )
            .to_owned(),
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let more = names.len().saturating_sub(limit);
    names.truncate(limit);
    let mut line = names.join("; ");
    if more > 0 {
        line.push_str("; ");
        line.push_str(&tr_args_for(
            language,
            "uia_notices.reflection_source_more",
            "{count} more",
            &[("count", &more.to_string())],
        ));
    }
    line
}

/// Show or change the daily look back. Turning it on needs a preview and its
/// confirmation. Turning it off applies at once.
#[derive(clap::Args, Debug)]
pub(super) struct Args {
    /// Omit it to show the state without any content.
    #[arg(value_enum)]
    state: Option<Switch>,
    /// Earliest local time of the look back, HH:MM.
    #[arg(long, default_value = "04:00")]
    at: String,
    /// IANA time zone, e.g. Europe/Berlin. The default is the zone of this system.
    #[arg(long)]
    time_zone: Option<String>,
    /// Also read the topics that are allowed for the personal mode.
    #[arg(long)]
    with_topics: bool,
    /// Confirmation returned for exactly this preview and current ledger revision.
    #[arg(long)]
    confirm: Option<String>,
}

/// Whether the owner turned the look back on. A missing ledger means off.
pub(super) fn approved(instance: &File, key: &AssistantInstanceKey) -> Result<bool, HostError> {
    Ok(
        entry_type_at(instance.as_fd(), Path::new(Ledger::FILE))?.is_some()
            && storage::read::<Ledger>(instance, key)?.approval.is_some(),
    )
}

/// Withdraw the approval with the assistant itself. A missing ledger stays missing.
pub(super) fn stop(instance: &File, key: &AssistantInstanceKey) -> Result<(), HostError> {
    if !approved(instance, key)? {
        return Ok(());
    }
    let mut store = Transaction::<Ledger>::begin(instance, key)?;
    store.data.withdraw();
    store.data.advance()?;
    store.save()
}

pub(super) fn manage(home: &Path, target: &Target, args: &Args) -> Result<Value, HostError> {
    match args.state {
        None => target.with_current_work_directory_at_live_epoch(|dir, catalog, record, _| {
            authority::require_owner(target)?;
            let ledger = storage::read::<Ledger>(dir, &record.instance)?;
            let now = Timestamp::now();
            let waiting = ledger.approval.as_ref().and_then(|approval| {
                waits_for(home, target, (dir, catalog, record), approval, &ledger, now)
            });
            Ok(status(&ledger, waiting, now))
        }),
        Some(Switch::On) => turn_on(home, target, args),
        Some(Switch::Off) => target.with_current_work_directory(|dir, record| {
            authority::require_owner(target)?;
            let known = storage::read::<Ledger>(dir, &record.instance)?;
            if known.approval.is_none() {
                return Ok(json!({"state": "unchanged", "reflection": "off"}));
            }
            let mut store = Transaction::<Ledger>::begin(dir, &record.instance)?;
            store.data.withdraw();
            store.data.advance()?;
            store.save()?;
            Ok(json!({"state": "applied", "reflection": "off"}))
        }),
    }
}

fn turn_on(home: &Path, target: &Target, args: &Args) -> Result<Value, HostError> {
    let words = language(home);
    let zone = args
        .time_zone
        .clone()
        .or_else(|| TimeZone::system().iana_name().map(str::to_owned))
        .filter(|name| name.len() <= 64 && TimeZone::get(name).is_ok())
        .ok_or_else(|| {
            HostError::Protocol(
                tr_for(
                    words,
                    "uia_notices.reflection_zone",
                    "Give a known IANA time zone, for example Europe/Berlin.",
                )
                .into(),
            )
        })?;
    let from: civil::Time = args.at.parse().map_err(|_| {
        HostError::Protocol(
            tr_for(
                words,
                "uia_notices.reflection_time",
                "Give the time as HH:MM.",
            )
            .into(),
        )
    })?;
    target.with_current_work_directory_at_live_epoch(|dir, catalog, record, epoch| {
        authority::require_owner(target)?;
        target.current_send_grant()?;
        require_remembered(home, dir, &record.canonical_session)?;
        if !catalog.policy(record)?.settings.memory_capture {
            return Err(HostError::Denied(
                tr_for(
                    words,
                    "uia_notices.reflection_memory_off",
                    "The assistant policy does not allow learning. Allow it there first.",
                )
                .into(),
            ));
        }
        let route = target.look_back_route(home, dir, record)?;
        let approval = Approval {
            device: target.member().device.clone(),
            owner: owner(record, target.member())?,
            destination: route.destination,
            zone: zone.clone(),
            from,
            at: Timestamp::now(),
            topics: args.with_topics,
        };
        let revision = storage::read::<Ledger>(dir, &record.instance)?.revision;
        let token = digest(&(
            "harw.personal-uia.look-back-approval/v1",
            target.profile_name(),
            target.directory_identity()?,
            epoch,
            &record.instance,
            revision,
            (&approval.device, approval.owner, approval.destination),
            (&approval.zone, approval.from, approval.topics),
        ))?
        .to_string();
        let applied = accepted(args.confirm.as_deref(), &token)?;
        if applied {
            let mut store = Transaction::<Ledger>::begin(dir, &record.instance)?;
            if store.data.revision != revision {
                return Err(busy());
            }
            store.data.align(&record.canonical_session);
            store.data.approval = Some(approval);
            store.data.advance()?;
            store.save()?;
        }
        let mut sources = vec!["conversation_after_approval", "verified_results"];
        if args.with_topics {
            sources.push("allowed_topics");
        }
        Ok(json!({
            "state": if applied { "applied" } else { "preview" },
            "reflection": "on", "instance": record.instance.instance_id,
            "provider": route.provider, "model": route.model,
            "sources": sources, "not_before": args.at, "time_zone": zone,
            "runs_per_day": 1, "max_candidates": MAX_CANDIDATES,
            "until_revoked": true, "changes_nothing_alone": true,
            "confirmation": (!applied).then_some(token),
        }))
    })
}

/// The first reason why no look back can run now. None means that it is due.
/// Without new messages a newly finished result can still start one, and the
/// status does not read the list of work.
fn waits_for(
    home: &Path,
    target: &Target,
    (dir, catalog, record): (&File, &PersonalUiaCatalog, &PersonalUiaRecord),
    approval: &Approval,
    ledger: &Ledger,
    now: Timestamp,
) -> Option<&'static str> {
    if !may_remember(dir, &record.canonical_session) {
        return Some("conversation_excluded");
    }
    if !permits(dir, catalog, record) {
        return Some("assistant_policy");
    }
    let member = target.member();
    if member.device == approval.device
        && !owner(record, member).is_ok_and(|current| current == approval.owner)
    {
        return Some("device_changed");
    }
    if !target
        .look_back_route(home, dir, record)
        .is_ok_and(|route| route.destination == approval.destination)
    {
        return Some("route_changed");
    }
    if due(approval, ledger.run.as_ref(), now).is_none() {
        return Some("time");
    }
    ledger.fresh().is_empty().then_some("no_new_messages")
}

/// Counts and fixed reasons only, no text, topic, message or device.
fn status(ledger: &Ledger, waiting: Option<&'static str>, now: Timestamp) -> Value {
    let open = |turn: &&Turn| turn.reflect;
    let oldest = ledger
        .turns
        .iter()
        .filter(open)
        .map(|turn| turn.noted_at)
        .min();
    let run = ledger.run.as_ref().map(|run| {
        json!({
            "day": run.day, "at": run.at, "stage": run.stage, "outcome": run.outcome,
            "candidates": run.candidates, "dropped": run.dropped, "tokens": run.tokens,
        })
    });
    json!({
        "reflection": if ledger.approval.is_some() { "on" } else { "off" },
        "not_before": ledger.approval.as_ref().map(|approval| approval.from),
        "time_zone": ledger.approval.as_ref().map(|approval| &approval.zone),
        "with_topics": ledger.approval.as_ref().map(|approval| approval.topics),
        "waiting_for": waiting, "last_run": run,
        "left_out": ledger.left_out, "episodes": ledger.episodes.len(),
        "open_turns": ledger.turns.iter().filter(open).count(),
        "open_preferences": ledger.turns.iter().filter(|turn| turn.slot.is_some()).count(),
        "cursor_age_seconds": oldest.map(|at| now.duration_since(at).as_secs().max(0)),
        "report_delivered": ledger.report.as_ref().map(|report| report.delivered),
    })
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::CoordinatorRef;

    use super::super::tests::{fixture, private_directory};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn time(text: &str) -> TestResult<Timestamp> {
        Ok(text.parse()?)
    }

    fn approval(at: Timestamp) -> TestResult<Approval> {
        Ok(Approval {
            device: DeviceId::try_from_str("phone")?,
            owner: ContentDigest::of(b"owner"),
            destination: ContentDigest::of(b"route"),
            zone: "Europe/Berlin".into(),
            from: "04:00".parse()?,
            at,
            topics: false,
        })
    }

    fn turn(id: &str, sequence: Option<u64>, slot: Option<&str>) -> TestResult<Turn> {
        let (record, member) = fixture()?;
        let done = sequence
            .map(|sequence| -> TestResult<Done> {
                Ok(Done {
                    assistant: ItemId::try_from_str(format!("reply-{id}"))?,
                    sequence,
                    witness: ContentDigest::of(id.as_bytes()),
                })
            })
            .transpose()?;
        Ok(Turn {
            source_instance: AssistantInstanceRef {
                key: record.instance,
                coordinator: CoordinatorRef {
                    node: record.coordinator_node,
                    key_fingerprint: record.coordinator_key,
                    epoch: NonZeroU64::MIN,
                },
            },
            config_revision: record.config_revision,
            request: ItemId::try_from_str(format!("request-{id}"))?,
            user: ItemId::try_from_str(id)?,
            digest: ContentDigest::of(id.as_bytes()),
            device: member.device,
            slot: slot.map(str::to_owned),
            reflect: slot.is_none(),
            opened_gap: false,
            noted_at: time("2026-05-01T10:00:00Z")?,
            tried_at: None,
            done,
        })
    }

    fn report(at: Timestamp) -> TestResult<Report> {
        let source = Ref::Turn {
            user: ItemId::try_from_str("private-message-id")?,
            at,
            witness: ContentDigest::of(b"witness"),
            digest: Some(ContentDigest::of(b"message")),
        };
        Ok(Report {
            id: WorkId::try_from_str("look-back-1")?,
            at,
            summary: Some("You planned the garden.".into()),
            sources: vec![source.clone()],
            candidates: vec![Proposal {
                kind: "reminder".into(),
                field: None,
                text: "Buy seeds on Friday.".into(),
                sources: vec![source],
                filed: None,
            }],
            left_out: 0,
            text: None,
            retry_until: at.checked_add(DELIVERY)?,
            delivered: false,
        })
    }

    fn reserved(at: Timestamp) -> TestResult<(Ledger, WorkId)> {
        let job = WorkId::try_from_str("job")?;
        let mut ledger = Ledger {
            approval: Some(approval(at)?),
            ..Ledger::default()
        };
        let day = "2026-05-02".parse()?;
        ledger.reserve(day, job.clone(), ContentDigest::of(b"state"), at);
        Ok((ledger, job))
    }

    fn read_until(through: u64, turns: u64) -> Read {
        Read {
            through,
            turns,
            works: Vec::new(),
            episodes: Vec::new(),
        }
    }

    #[test]
    fn the_ledger_is_off_by_default_and_reading_it_creates_nothing() -> TestResult {
        let (folder, dir) = private_directory()?;
        let record = fixture()?.0;
        let ledger = storage::read::<Ledger>(&dir, &record.instance)?;
        assert!(ledger.approval.is_none() && ledger.valid());
        assert!(!note_turn(&dir, &record, turn("one", Some(1), None)?)?);
        assert_eq!(std::fs::read_dir(folder.path())?.count(), 0);
        assert!(serde_json::from_str::<Ledger>("{}").is_ok_and(|empty| empty.revision == 0));
        assert!(serde_json::from_str::<Ledger>(r#"{"other":1}"#).is_err());
        Ok(())
    }

    #[test]
    fn a_preference_is_noted_without_an_approval_but_is_no_source() -> TestResult {
        let (_folder, dir) = private_directory()?;
        let record = fixture()?.0;
        let slot = Some("tone/instance");
        assert!(note_turn(&dir, &record, turn("one", None, slot)?)?);
        assert!(note_turn(&dir, &record, turn("one", Some(3), slot)?)?);
        let stored = storage::read::<Ledger>(&dir, &record.instance)?;
        assert_eq!(stored.turns.len(), 1);
        assert_eq!(stored.turns[0].sequence(), Some(3));
        assert!(!stored.turns[0].reflect && stored.fresh().is_empty());

        // With an approval the same kind of message is a source as well.
        let mut store = Transaction::<Ledger>::begin(&dir, &record.instance)?;
        store.data.approval = Some(approval(Timestamp::now())?);
        store.save()?;
        drop(store);
        assert!(note_turn(&dir, &record, turn("two", Some(5), None)?)?);
        let stored = storage::read::<Ledger>(&dir, &record.instance)?;
        assert_eq!(stored.fresh().len(), 1);

        // Another conversation leaves nothing behind.
        let mut other = record.clone();
        other.canonical_session = SessionId::try_from_str("other")?;
        assert!(note_turn(&dir, &other, turn("three", Some(1), None)?)?);
        let stored = storage::read::<Ledger>(&dir, &record.instance)?;
        assert_eq!(stored.turns.len(), 1);
        assert!(stored.approval.is_some());
        Ok(())
    }

    #[test]
    fn a_stored_report_survives_a_round_trip_and_every_list_is_bounded() -> TestResult {
        let (folder, dir) = private_directory()?;
        let key = fixture()?.0.instance;
        let now = time("2026-05-02T10:00:00Z")?;
        let mut store = Transaction::<Ledger>::begin(&dir, &key)?;
        store.data.report = Some(report(now)?);
        store.data.turns.push(turn("one", Some(1), None)?);
        store.save()?;
        drop(store);
        assert!(storage::read::<Ledger>(&dir, &key)?.report == Some(report(now)?));
        let sealed = std::fs::read(folder.path().join(Ledger::FILE))?;
        assert!(!sealed.windows(6).any(|part| part == b"garden"));

        let mut ledger = Ledger::default();
        for _ in 0..2 {
            ledger.turns.push(turn("one", Some(1), None)?);
        }
        assert!(!ledger.valid());
        let bad = |edit: fn(&mut Report)| -> TestResult<bool> {
            let mut report = report(now)?;
            edit(&mut report);
            Ok(!report.valid())
        };
        assert!(bad(|report| report.candidates[0].sources.clear())?);
        assert!(bad(|report| {
            let row = report.candidates[0].clone();
            report.candidates.resize(MAX_CANDIDATES + 1, row);
        })?);
        assert!(bad(
            |report| report.summary = Some("x".repeat(MAX_SUMMARY_BYTES + 1))
        )?);
        assert!(bad(
            |report| report.candidates[0].field = Some("strengths".into())
        )?);
        let works = (0..=MAX_WORKS).map(|index| ContentDigest::of(&index.to_le_bytes()));
        let ledger = Ledger {
            works: works.collect(),
            ..Ledger::default()
        };
        assert!(!ledger.valid());
        Ok(())
    }

    #[test]
    fn a_full_list_gives_up_its_oldest_source_and_counts_it() -> TestResult {
        let mut ledger = Ledger::default();
        ledger.put(turn("preference", Some(0), Some("tone/instance"))?);
        for index in 1..MAX_TURNS as u64 {
            ledger.put(turn(&format!("turn-{index}"), Some(index), None)?);
        }
        assert_eq!((ledger.turns.len(), ledger.left_out), (MAX_TURNS, 0));
        ledger.put(turn("last", Some(9999), None)?);
        assert_eq!((ledger.turns.len(), ledger.left_out), (MAX_TURNS, 1));
        assert!(ledger.position(&ItemId::try_from_str("turn-1")?).is_none());
        assert!(
            ledger
                .position(&ItemId::try_from_str("preference")?)
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn it_runs_once_a_day_in_the_stored_zone_and_never_repeats_a_day() -> TestResult {
        let approval = approval(time("2026-05-01T10:00:00Z")?)?;
        // 03:59 and 04:00 in Berlin.
        assert!(due(&approval, None, time("2026-05-02T01:59:00Z")?).is_none());
        let first = time("2026-05-02T02:00:00Z")?;
        let day = due(&approval, None, first).ok_or("due")?;
        assert_eq!(day.to_string(), "2026-05-02");
        let (mut ledger, job) = reserved(first)?;
        ledger.finish(&job, Outcome::NoChange, None);
        let run = ledger.run.as_ref();
        assert!(due(&approval, run, time("2026-05-02T20:00:00Z")?).is_none());
        // The clock was set back by a day.
        assert!(due(&approval, run, time("2026-05-01T12:00:00Z")?).is_none());
        // Already the next day in Berlin, but before the hour.
        assert!(due(&approval, run, time("2026-05-02T22:30:00Z")?).is_none());
        assert!(due(&approval, run, time("2026-05-03T02:00:00Z")?).is_some());
        let unknown = Approval {
            zone: "never/a-zone".into(),
            ..approval
        };
        assert!(due(&unknown, None, first).is_none());
        Ok(())
    }

    #[test]
    fn only_new_sources_change_the_state() -> TestResult {
        let turns = vec![turn("one", Some(1), None)?];
        let work = |key: &[u8]| -> TestResult<Finished> {
            Ok(Finished {
                key: ContentDigest::of(key),
                trigger: WorkId::try_from_str("trigger")?,
                work: WorkId::try_from_str("work")?,
                at: time("2026-05-01T10:00:00Z")?,
            })
        };
        let state = source_state(&turns, &[])?;
        assert_eq!(state, source_state(&turns, &[])?);
        assert_ne!(state, source_state(&turns, &[work(b"one")?])?);
        assert_ne!(state, source_state(&[], &[work(b"one")?])?);
        Ok(())
    }

    #[test]
    fn a_stopped_run_uses_its_day_and_keeps_its_sources() -> TestResult {
        let at = time("2026-05-02T02:00:00Z")?;
        let (mut ledger, job) = reserved(at)?;
        ledger.turns.push(turn("one", Some(1), None)?);
        ledger.finish(&job, Outcome::Interrupted, None);
        let run = ledger.run.clone().ok_or("run")?;
        assert_eq!((run.stage, run.tokens), (Stage::Done, None));
        assert_eq!(run.outcome, Some(Outcome::Interrupted));
        assert_eq!((ledger.fresh().len(), ledger.through), (1, 0));
        // The same sources keep their state, so they are not sent again.
        assert_eq!(ledger.last_state, Some(ContentDigest::of(b"state")));
        // A late answer of the stopped run is not taken.
        let late = ledger.accept(&job, read_until(2, 1), None, BTreeMap::new(), None);
        assert!(matches!(late, Err(HostError::Revoked)));
        assert_eq!(ledger.through, 0);
        Ok(())
    }

    #[test]
    fn a_valid_answer_moves_the_cursor_and_keeps_waiting_preferences() -> TestResult {
        let at = time("2026-05-02T02:00:00Z")?;
        let (mut ledger, job) = reserved(at)?;
        let mut preference = turn("preference", Some(2), Some("tone/instance"))?;
        preference.reflect = true;
        ledger.turns = vec![
            turn("too-old", Some(1), None)?,
            preference,
            turn("used", Some(3), None)?,
            turn("newer", Some(9), None)?,
        ];
        ledger.accept(
            &job,
            read_until(4, 2),
            Some(report(at)?),
            BTreeMap::new(),
            Some(40),
        )?;
        assert_eq!((ledger.through, ledger.left_out), (4, 1));
        let left: Vec<_> = ledger.turns.iter().map(|turn| turn.user.as_str()).collect();
        assert_eq!(left, ["preference", "newer"]);
        assert_eq!(ledger.fresh().len(), 1);

        // Filing after a stop starts from the stored answer and ends once.
        let run = ledger.run.clone().ok_or("run")?;
        assert_eq!((run.stage, run.candidates), (Stage::Answered, 1));
        let mut shown = report(at)?;
        shown.text = Some("text".into());
        ledger.filed(Some(shown), vec![Dropped::Duplicate]);
        ledger.filed(None, vec![Dropped::Duplicate]);
        let run = ledger.run.clone().ok_or("run")?;
        assert_eq!(run.outcome, Some(Outcome::Reported));
        assert_eq!(run.dropped.get(&Dropped::Duplicate), Some(&1));
        assert!(ledger.report.is_some());
        Ok(())
    }

    #[test]
    fn a_gap_closes_only_with_the_last_message_that_waits() -> TestResult {
        let slot = Some("tone/instance");
        let id = |name: &str| ItemId::try_from_str(name);
        let mut ledger = Ledger::default();
        for name in ["one", "two"] {
            ledger.put(turn(name, Some(1), slot)?);
        }
        ledger.turns[0].opened_gap = true;
        assert!(!ledger.closes_gap(&id("one")?));
        ledger.settle(&id("one")?);
        assert!(ledger.closes_gap(&id("two")?));

        // A lost message leaves the setting incomplete for good.
        ledger.put(turn("three", Some(2), slot)?);
        ledger.lose(&id("three")?);
        assert!(!ledger.closes_gap(&id("two")?));
        // So does a gap that no noted message opened.
        ledger.turns.clear();
        ledger.put(turn("four", Some(3), slot)?);
        assert!(!ledger.closes_gap(&id("four")?));
        Ok(())
    }

    #[test]
    fn an_open_row_is_tried_again_only_after_a_while() -> TestResult {
        let mut ledger = Ledger::default();
        ledger.put(turn("open", None, None)?);
        ledger.put(turn("done", Some(1), None)?);
        let noted = time("2026-05-01T10:00:00Z")?;
        assert!(ledger.unsettled(noted).is_empty());
        let later = noted.checked_add(SETTLING)?;
        assert_eq!(ledger.unsettled(later).len(), 1);
        ledger.turns[0].tried_at = Some(later);
        assert!(ledger.unsettled(later).is_empty());
        assert_eq!(ledger.unsettled(later.checked_add(TRY_AGAIN)?).len(), 1);

        // Found behind the cursor, it is no source any more.
        ledger.through = 5;
        let done = turn("open", Some(3), None)?.done.ok_or("done")?;
        ledger.complete(&ItemId::try_from_str("open")?, done);
        assert_eq!((ledger.turns.len(), ledger.left_out), (1, 1));
        Ok(())
    }

    #[test]
    fn forgetting_and_withdrawing_erase_what_was_read() -> TestResult {
        let at = time("2026-05-02T02:00:00Z")?;
        let (mut ledger, _) = reserved(at)?;
        ledger.report = Some(report(at)?);
        ledger.put(turn("one", Some(1), None)?);
        ledger.put(turn("two", Some(2), Some("tone/instance"))?);
        assert!(ledger.outdated(at.checked_add(SHOWN)?) && !ledger.outdated(at));
        ledger.forget();
        assert!(!ledger.holds_memory() && ledger.approval.is_some());
        assert_eq!(ledger.turns.len(), 1);
        assert_eq!(
            ledger.run.as_ref().and_then(|run| run.outcome),
            Some(Outcome::Interrupted)
        );
        ledger.withdraw();
        assert!(ledger.approval.is_none());
        Ok(())
    }

    #[test]
    fn the_status_holds_no_text_message_or_device() -> TestResult {
        let at = time("2026-05-02T02:00:00Z")?;
        let (mut ledger, _) = reserved(at)?;
        ledger.report = Some(report(at)?);
        ledger.put(turn("private-message-id", Some(1), Some("tone/instance"))?);
        let shown = status(&ledger, Some("time"), at).to_string();
        for private in ["garden", "seeds", "private-message-id", "phone", "tone"] {
            assert!(!shown.contains(private), "{private}");
        }
        assert!(status(&ledger, None, at)["last_run"]["tokens"].is_null());
        assert_eq!(status(&Ledger::default(), None, at)["reflection"], "off");
        Ok(())
    }

    #[test]
    fn a_report_counts_as_delivered_only_with_its_entry() -> TestResult {
        let (_folder, dir) = private_directory()?;
        let (record, member) = fixture()?;
        let id = WorkId::try_from_str("look-back-1")?;
        let now = Timestamp::now();
        let writer = |grant_revision, created_at: Timestamp| -> TestResult<Writer<'_>> {
            Ok(Writer {
                dir: &dir,
                record: &record,
                member: &member,
                grant_revision,
                due: None,
                created_at,
                retry_until: created_at.checked_add(DELIVERY)?,
            })
        };
        let first = NonZeroU64::MIN;
        // The clock was set back, or the time for delivery is over.
        for at in [now.checked_add(DELIVERY)?, now.checked_sub(DELIVERY)?] {
            let refused = enter(&writer(first, at)?, &id, "text");
            assert!(matches!(refused, Err(HostError::Revoked)));
            assert!(!notices::reported(&dir, &record.instance, &id)?);
        }
        let later = first.checked_add(1).ok_or("revision")?;
        for grant in [first, first, later] {
            enter(&writer(grant, now)?, &id, "text")?;
        }
        assert!(notices::reported(&dir, &record.instance, &id)?);
        Ok(())
    }

    #[test]
    fn a_report_names_its_sources_by_time_and_always_fits() -> TestResult {
        let at = time("2026-05-02T02:00:00Z")?;
        let mut report = report(at)?;
        report.left_out = 3;
        let text = report_text(UiLanguage::English, &TimeZone::UTC, &report);
        for part in [
            "2026-05-02",
            "You planned the garden.",
            "conversation 2026-05-02 02:00",
            "1. Possible reminder: Buy seeds on Friday.",
            "Nothing was saved or started.",
        ] {
            assert!(text.contains(part), "{part}");
        }
        assert!(!text.contains("private-message-id"));

        report.summary = Some("ä".repeat(MAX_SUMMARY_BYTES / 2));
        report.candidates[0].text = format!("{}\u{2028}x", "ü".repeat(700));
        let row = report.candidates[0].clone();
        report.candidates.resize(MAX_CANDIDATES, row);
        let text = report_text(UiLanguage::English, &TimeZone::UTC, &report);
        assert!(text.len() <= MAX_REPORT_BYTES && !text.contains('\u{2028}'));
        assert!(text.contains("5. ") && text.contains("Nothing was saved or started."));
        Ok(())
    }

    #[test]
    fn only_a_filed_proposal_says_that_it_waits() -> TestResult {
        let mut report = report(time("2026-05-02T02:00:00Z")?)?;
        let waits = "Waits among the suggestions for your decision.";
        let mut shown = |kind: &str, filed| {
            report.candidates[0].kind = kind.to_owned();
            report.candidates[0].filed = filed;
            report_text(UiLanguage::English, &TimeZone::UTC, &report).contains(waits)
        };
        for kind in [REMINDER, RESEARCH, FOLLOW_UP] {
            assert!(shown(kind, Some(true)), "{kind}");
            assert!(!shown(kind, Some(false)) && !shown(kind, None), "{kind}");
        }
        // A note waits in its own review.
        assert!(!shown(NOTE, Some(true)));

        report.summary = Some("ä".repeat(MAX_SUMMARY_BYTES / 2));
        report.candidates[0].kind = REMINDER.into();
        report.candidates[0].filed = Some(true);
        report.candidates[0].text = "ü".repeat(MAX_TEXT_BYTES / 2);
        let row = report.candidates[0].clone();
        report.candidates.resize(MAX_CANDIDATES, row);
        let text = report_text(UiLanguage::English, &TimeZone::UTC, &report);
        assert!(text.len() <= MAX_REPORT_BYTES);
        assert_eq!(text.matches(waits).count(), MAX_CANDIDATES);
        assert!(text.contains("Nothing was saved or started."));
        Ok(())
    }

    #[test]
    fn a_proposal_asks_for_what_the_look_back_cannot_know() -> TestResult {
        let mut row = report(time("2026-05-02T02:00:00Z")?)?.candidates.remove(0);
        // The text names a day, but no time is read from it.
        let asked = draft(&row, "Europe/Berlin").ok_or("no reminder")?;
        let AssistantIntentBody::Remind {
            text,
            due_at: None,
            time_zone,
            repeat: None,
        } = &asked.body
        else {
            return Err("a time was invented".into());
        };
        assert_eq!((text, time_zone.as_str()), (&row.text, "Europe/Berlin"));
        assert_eq!(asked.question, Some(AssistantIntentQuestion::Time));

        row.kind = RESEARCH.into();
        let asked = draft(&row, "UTC").ok_or("no research")?;
        assert!(matches!(
            &asked.body,
            AssistantIntentBody::Research { topic, url: None, due_at: None, repeat: None, .. }
                if *topic == row.text
        ));
        assert_eq!(asked.question, Some(AssistantIntentQuestion::Source));

        row.kind = FOLLOW_UP.into();
        let thread = draft(&row, "UTC").ok_or("no thread")?;
        assert!(matches!(
            &thread.body,
            AssistantIntentBody::Note { text } if *text == row.text
        ));
        assert!(thread.question.is_none());
        for kind in ["memory", SUGGESTION, CONNECTION] {
            row.kind = kind.into();
            assert!(draft(&row, "UTC").is_none(), "{kind}");
        }

        row.kind = REMINDER.into();
        row.sources.push(Ref::Topic {
            space: "garden".into(),
            fact: "seeds".into(),
            revision: 1,
            digest: ContentDigest::of(b"fact"),
        });
        assert!(draft(&row, "UTC").is_none());
        Ok(())
    }

    #[test]
    fn a_repeated_pass_finds_the_same_proposal() -> TestResult {
        let (_folder, dir) = private_directory()?;
        let key = fixture()?.0.instance;
        let mut row = report(time("2026-05-02T02:00:00Z")?)?.candidates.remove(0);
        let put = |row: &Proposal| -> TestResult<Filed> {
            let (source, digest) = origin(&key, row)?;
            let draft = draft(row, "UTC").ok_or("no draft")?;
            Ok(personal_uia_intents::file(
                &dir,
                &key,
                &source,
                draft,
                digest,
                || true,
            )?)
        };
        let (message, digest) = origin(&key, &row)?;
        assert_eq!(message.as_str(), "private-message-id");
        assert_eq!(digest, ContentDigest::of(b"message"));
        let first = put(&row)?;
        assert!(matches!(first, Filed::Waiting(_)));
        assert_eq!(put(&row)?, first);

        // An older ledger knows no digest, so all sources name the proposal.
        if let Ref::Turn { digest, .. } = &mut row.sources[0] {
            *digest = None;
        }
        let (source, digest) = origin(&key, &row)?;
        assert!(source != message && source == origin(&key, &row)?.0);
        assert_eq!(digest, ContentDigest::of(row.text.as_bytes()));
        let second = put(&row)?;
        assert_ne!(second, first);
        assert_eq!(put(&row)?, second);
        Ok(())
    }

    #[test]
    fn an_older_ledger_names_no_message_digest() -> TestResult {
        let mut old = serde_json::to_value(report(time("2026-05-02T02:00:00Z")?)?)?;
        let source = old["sources"][0].as_object_mut().ok_or("source")?;
        assert!(source.remove("digest").is_some());
        let report: Report = serde_json::from_value(old)?;
        assert!(matches!(report.sources[0], Ref::Turn { digest: None, .. }));
        // What an older version wrote stays as it was.
        let kept = serde_json::to_value(&report)?;
        assert!(kept["sources"][0].get("digest").is_none());
        Ok(())
    }

    #[test]
    fn a_source_loses_its_secret_before_it_is_shortened() {
        let secret = "key = sk-abcdefghijklmnopqrstuvwxyz";
        let text = format!("{} {secret}", "x".repeat(690));
        assert!(!quoted(&text, 700).contains("sk-"));
        assert_eq!(cut("aä", 2), "a");
        assert!(!clean(secret) && clean("Water the plants."));
    }
}
