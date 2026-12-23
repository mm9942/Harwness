//! Protection state of the server: which security findings the selected
//! assistant accompanies and with which duties. The browser only sees random
//! handles. Assignment ids, the sharing revision and the review token stay in
//! this bridge. A change is previewed against a fresh read and sent once.
//! Work on a current finding goes the same way, and after a lost answer only
//! its state is asked for. Automatic checks and learned content are read for
//! one assignment. Each change of them is proposed and then sent once, and
//! after a lost answer the page only reads again.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssignedIncident, AssistantDefenseAction as Call, AssistantDefenseAssignment as Assignment,
    AssistantDefenseChange as Change, AssistantDefenseCheckLimits as CheckLimits,
    AssistantDefenseCheckSource as CheckSource, AssistantDefenseChecks as Checks,
    AssistantDefenseChecksState as ChecksState, AssistantDefenseChoices as Choices,
    AssistantDefenseControl as HostControl, AssistantDefenseControlKind as ControlKind,
    AssistantDefenseDecision as Decision, AssistantDefenseDecisionUse as Use,
    AssistantDefenseDuty as Duty, AssistantDefenseEvidence as Evidence,
    AssistantDefenseField as Field, AssistantDefenseFieldValue as FieldValue,
    AssistantDefenseLearnedField as Learned, AssistantDefenseLearning as Learning,
    AssistantDefenseLesson as Lesson, AssistantDefenseMissing as Reason,
    AssistantDefensePermittedChecks as Permitted, AssistantDefensePolicy as Policy,
    AssistantDefenseProcessor as Processor, AssistantDefenseReply as Reply,
    AssistantDefenseResult as Outcome, AssistantDefenseScope as Scope,
    AssistantDefenseSuggestion as Suggestion, AssistantDefenseSuggestionState as Standing,
    AssistantDefenseView, AssistantDefenseWork, AssistantDefenseWorkKind as Kind,
    AssistantInstanceId, DodError, EndpointKind, RemoteCallErrorKind, RemoteConnectErrorKind,
    RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{
    BrowserAccess, Capability, Failure, Result, Session, grant_deadline, pairing, token,
};
use super::{Handled, Slot};
use crate::attach_cmd::hosted::discovery::Roster;

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device,
    run,
};

const LEASE: Duration = Duration::from_secs(90);

/// Belongs to one selection and ends with it.
#[derive(Default)]
pub(in super::super) struct State {
    refused: Refusal,
    visit: Option<Visit>,
    proposal: Option<Proposal>,
    board: Option<Board>,
    order: Option<Order>,
    asked: Option<Asked>,
    place: Option<Place>,
    desk: Option<Desk>,
    motion: Option<Motion>,
}

/// A refused function explains itself once and is hidden afterwards, until the
/// assistant is selected again.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Refusal {
    #[default]
    No,
    Explained,
    Hidden,
}

impl State {
    /// Another view was opened.
    pub(in super::super) fn withdraw(&mut self) {
        self.visit = None;
        self.proposal = None;
        self.board = None;
        self.order = None;
        self.asked = None;
        self.place = None;
        self.desk = None;
        self.motion = None;
        if self.refused == Refusal::Explained {
            self.refused = Refusal::Hidden;
        }
    }
}

/// The rows on display. They only serve as a comparison with a fresh read.
struct Visit {
    grant: NonZeroU64,
    share: NonZeroU64,
    writable: bool,
    rows: Vec<(String, Assignment)>,
    choices: Choices,
}

/// One host preview. It is sent at most once.
struct Proposal {
    handle: String,
    digest: blake3::Hash,
    change: Change,
    review: String,
    review_until: Timestamp,
    until: Instant,
    grant: NonZeroU64,
    share: NonZeroU64,
    device: bool,
}

/// The current findings on display and what may be asked for each of them.
struct Board {
    grant: NonZeroU64,
    share: NonZeroU64,
    until: Instant,
    findings: Vec<Finding>,
    /// None if the assistants could not be read, which is not an empty list.
    reviewers: Option<Vec<Reviewer>>,
}

/// One live finding of the selected assistant.
struct Finding {
    handle: String,
    rule: String,
    /// None if not exactly one assignment covers it. Then nothing is offered.
    terms: Option<Covered>,
    finding_id: String,
    sentinel: String,
    sequence: u64,
    record_digest: String,
}

/// The assignment as it was read together with the finding.
struct Covered {
    id: String,
    /// Revision of the state. The finding itself only names that of the terms.
    revision: NonZeroU64,
    processor: Option<Processor>,
    offers: Vec<Offer>,
}

struct Reviewer {
    handle: String,
    instance: AssistantInstanceId,
    name: String,
}

/// One host preview of work. It is sent at most once.
struct Order {
    handle: String,
    digest: blake3::Hash,
    work: AssistantDefenseWork,
    review: String,
    review_until: Timestamp,
    until: Instant,
    grant: NonZeroU64,
    share: NonZeroU64,
}

/// The last work that was asked for. It is kept only to ask for its state.
struct Asked {
    work: AssistantDefenseWork,
    grant: NonZeroU64,
    share: NonZeroU64,
}

/// The assignment whose checks or learned content are on display. It stays
/// after a change, so that the same part can be read again.
struct Place {
    handle: String,
    id: String,
}

/// Checks or learned content of one assignment, as they were read.
struct Desk {
    grant: NonZeroU64,
    share: NonZeroU64,
    until: Instant,
    /// Revision of the state. A change of what was learned moves it.
    revision: NonZeroU64,
    sheet: Sheet,
}

enum Sheet {
    Checks(Box<Checks>),
    Learning(Box<Learning>, Handles),
}

/// Random names for what the learned content lists, in the same order.
#[derive(Default)]
struct Handles {
    decisions: Vec<String>,
    answers: Vec<String>,
    suggestions: Vec<String>,
    /// One list for each listed field.
    lessons: Vec<Vec<String>>,
}

/// One host preview of a control. It is sent at most once.
struct Motion {
    handle: String,
    digest: blake3::Hash,
    control: HostControl,
    review: String,
    review_until: Timestamp,
    until: Instant,
    grant: NonZeroU64,
    share: NonZeroU64,
    device: bool,
}

/// Work that the effective duties allow, in the words of the browser.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Offer {
    Assess,
    Recommend,
    Analyze,
    FindingRecord,
    DefenseAudit,
    SecondReview,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Open {},
    Preview {
        change: Wish,
    },
    Apply {
        review: String,
        change: Wish,
    },
    /// The current findings of this assistant.
    Findings {},
    /// Prepares work on one of them. Nothing starts.
    Ask {
        finding: String,
        work: Task,
    },
    Start {
        review: String,
        finding: String,
        work: Task,
    },
    /// How far the last sent work is. It is never sent again.
    State {},
    /// The automatic checks of one assignment.
    Checks {
        assignment: String,
    },
    /// What was learned under one assignment.
    Learning {
        assignment: String,
    },
    /// Prepares one change of either. Nothing is stored.
    Propose {
        control: Control,
    },
    Settle {
        review: String,
        control: Control,
    },
}

/// A change of the checks or of what was learned, in the words of the browser.
/// Decisions, answers, suggestions and lessons are handles and never ids.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    AllowChecks {
        /// Positions in the shown diagnostic permission.
        sources: Vec<u8>,
        session: bool,
        status: bool,
        progress: bool,
        max_queries: u32,
        max_secs: u16,
        budget: u16,
        capture: bool,
        escalate: bool,
    },
    WithdrawChecks {},
    EnableField {
        field: Field,
    },
    DisableField {
        field: Field,
    },
    PinField {
        field: Field,
    },
    UnpinField {
        field: Field,
    },
    ClearField {
        field: Field,
    },
    Observe {
        decision: String,
        field: Field,
        value: FieldValue,
    },
    UseDecision {
        decision: String,
        usage: Use,
    },
    LearnAnswer {
        answer: String,
    },
    AcceptLesson {
        suggestion: String,
        wording: Option<String>,
    },
    DeclineLesson {
        suggestion: String,
    },
    RewordLesson {
        lesson: String,
        wording: Option<String>,
    },
    RemoveLesson {
        lesson: String,
    },
}

impl Control {
    /// Only a change that takes something back works without the enrolled
    /// device. Always the opposite of [`ControlKind::shrinks`].
    fn needs_device(&self) -> bool {
        match self {
            Self::WithdrawChecks {}
            | Self::DisableField { .. }
            | Self::ClearField { .. }
            | Self::RemoveLesson { .. }
            | Self::UseDecision {
                usage: Use::Forget, ..
            } => false,
            Self::AllowChecks { .. }
            | Self::EnableField { .. }
            | Self::PinField { .. }
            | Self::UnpinField { .. }
            | Self::Observe { .. }
            | Self::UseDecision { .. }
            | Self::LearnAnswer { .. }
            | Self::AcceptLesson { .. }
            | Self::DeclineLesson { .. }
            | Self::RewordLesson { .. } => true,
        }
    }

    /// Shown on the enrolled device next to the checksum. Names and an own
    /// wording stay in the page.
    fn summary(&self, end: Option<Timestamp>) -> String {
        let end = end.map_or_else(|| "bis zum Widerruf".to_owned(), |end| format!("bis {end}"));
        let text = match self {
            Self::AllowChecks {
                sources, budget, ..
            } => format!(
                "automatische Prüfungen erlauben: Quellen {}, höchstens {budget} in 24 Stunden · {end}",
                sources.len()
            ),
            Self::WithdrawChecks {} => "automatische Prüfungen zurücknehmen".to_owned(),
            Self::EnableField { .. } => format!("Feld für Gelerntes einschalten · {end}"),
            Self::DisableField { .. } => "Feld für Gelerntes ausschalten".to_owned(),
            Self::PinField { .. } => "Feld für Gelerntes festhalten".to_owned(),
            Self::UnpinField { .. } => "Feld für Gelerntes lösen".to_owned(),
            Self::ClearField { .. } => "Feld für Gelerntes leeren".to_owned(),
            Self::Observe { .. } => format!("Merkmal für eine Antwort festlegen · {end}"),
            Self::UseDecision { .. } => "Verwendung einer Entscheidung ändern".to_owned(),
            Self::LearnAnswer { .. } => format!("aus einer eigenen Antwort lernen · {end}"),
            Self::AcceptLesson { .. } => format!("Lehre annehmen · {end}"),
            Self::DeclineLesson { .. } => "Vorschlag ablehnen".to_owned(),
            Self::RewordLesson { .. } => "eigene Worte zu einer Lehre ändern".to_owned(),
            Self::RemoveLesson { .. } => "Lehre entfernen".to_owned(),
        };
        format!("Serverschutz, {text}")
    }
}

/// Work in the words of the browser. `reviewer` is a handle and never an id.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Task {
    Assess {},
    Recommend {},
    Analyze {},
    Collect {
        evidence: Evidence,
    },
    SecondReview {
        reviewer: String,
        max_tokens: u32,
        wall_secs: u32,
    },
}

impl Task {
    fn offer(&self) -> Offer {
        match self {
            Self::Assess {} => Offer::Assess,
            Self::Recommend {} => Offer::Recommend,
            Self::Analyze {} => Offer::Analyze,
            Self::Collect {
                evidence: Evidence::FindingRecord,
            } => Offer::FindingRecord,
            Self::Collect {
                evidence: Evidence::DefenseAudit,
            } => Offer::DefenseAudit,
            Self::SecondReview { .. } => Offer::SecondReview,
        }
    }

    /// Shown on the enrolled device next to the checksum. Names stay in the
    /// page.
    fn summary(&self) -> String {
        match self {
            Self::Assess {} => "Serverschutz, Einschätzung zu einem Befund".to_owned(),
            Self::Recommend {} => "Serverschutz, Empfehlung zu einem Befund".to_owned(),
            Self::Analyze {} => "Serverschutz, isolierte Auswertung eines Befunds".to_owned(),
            Self::Collect {
                evidence: Evidence::FindingRecord,
            } => "Serverschutz, Befundeintrag sichern".to_owned(),
            Self::Collect {
                evidence: Evidence::DefenseAudit,
            } => "Serverschutz, Protokoll der Schutzaktionen sichern".to_owned(),
            Self::SecondReview {
                max_tokens,
                wall_secs,
                ..
            } => format!(
                "Serverschutz, zweite Prüfung eines Befunds: höchstens {max_tokens} Tokens und {wall_secs} Sekunden"
            ),
        }
    }
}

/// A change in the words of the browser. Without `lifetime_secs` it lasts until
/// revoked, or as long as its assignment.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wish {
    Assign {
        assignment: Option<String>,
        scope: Scope,
        policy: Policy,
        /// Position in the shown processors.
        processor: Option<u8>,
        lifetime_secs: Option<u32>,
    },
    Grant {
        assignment: String,
        duties: Vec<Duty>,
        lifetime_secs: Option<u32>,
    },
    Revoke {
        assignment: String,
    },
    Unassign {
        assignment: String,
    },
}

impl Wish {
    /// Only a change that can add something needs the enrolled device.
    fn needs_device(&self) -> bool {
        match self {
            Self::Assign { .. } | Self::Grant { .. } => true,
            Self::Revoke { .. } | Self::Unassign { .. } => false,
        }
    }
}

/// The host decides about the release, so this is only a candidate.
fn available(session: &Session) -> bool {
    session.defense.refused != Refusal::Hidden
        && session.permissions.as_ref().is_some_and(|grant| {
            [
                Capability::Discover,
                Capability::ReadConversation,
                Capability::SendMessage,
            ]
            .iter()
            .all(|right| grant.capabilities.contains(right))
        })
}

/// Work can use tokens and store evidence, so starting it always needs the
/// device.
fn needs_device(operation: &Value) -> bool {
    match Operation::deserialize(operation) {
        Ok(Operation::Apply { change, .. }) => change.needs_device(),
        Ok(Operation::Start { .. }) => true,
        Ok(Operation::Settle { control, .. }) => control.needs_device(),
        Ok(
            Operation::Open {}
            | Operation::Preview { .. }
            | Operation::Findings {}
            | Operation::Ask { .. }
            | Operation::State {}
            | Operation::Checks { .. }
            | Operation::Learning { .. }
            | Operation::Propose { .. },
        )
        | Err(_) => false,
    }
}

fn run<'a>(
    session: &'a mut Session,
    home: &'a Path,
    access: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(handle(session, home, access, operation))
}

async fn handle(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    operation: Value,
) -> Result<Value> {
    // Any further step ends an earlier preview, even an unreadable one.
    let proposal = session.defense.proposal.take();
    let order = session.defense.order.take();
    let motion = session.defense.motion.take();
    let operation: Operation = serde_json::from_value(operation).map_err(|_| Failure::Invalid)?;
    if session.chat.pending() {
        return Err(Failure::Unknown);
    }
    match operation {
        Operation::Open {} => open(session, home).await,
        Operation::Preview { change } => preview(session, home, &change).await,
        Operation::Apply { review, change } => {
            let proposal = proposal.ok_or(Failure::Review)?;
            apply(session, home, access, proposal, &review, &change).await
        }
        Operation::Findings {} => findings(session, home).await,
        Operation::Ask { finding, work } => ask(session, home, &finding, &work).await,
        Operation::Start {
            review,
            finding,
            work,
        } => {
            let order = order.ok_or(Failure::Review)?;
            start_work(session, home, access, order, &review, (&finding, &work)).await
        }
        Operation::State {} => work_state(session, home).await,
        Operation::Checks { assignment } => read(session, home, assignment, Part::Checks).await,
        Operation::Learning { assignment } => read(session, home, assignment, Part::Learning).await,
        Operation::Propose { control } => propose(session, home, &control).await,
        Operation::Settle { review, control } => {
            let motion = motion.ok_or(Failure::Review)?;
            settle(session, home, access, motion, &review, &control).await
        }
    }
}

enum Answer {
    Reply(Box<Reply>, Instant),
    /// A final display without any further step.
    Status(Value),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Missing {
    /// The function is not installed for this device.
    Function,
    /// The owner has not released it for this device.
    Sharing,
}

/// `Failure::from` would end the login for both of these answers.
fn missing(error: &SdkError) -> Option<Missing> {
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                ) =>
        {
            Some(Missing::Function)
        }
        SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityRevoked | RemoteCallErrorKind::AuthorityDenied,
        ) => Some(Missing::Sharing),
        _ => None,
    }
}

/// An older host cannot read these calls and answers with a plain protocol
/// error. The same error on any other call says nothing of that kind.
fn newer(action: &Call) -> Option<&'static str> {
    match action {
        Call::Ask { .. } => Some("work_unsupported"),
        Call::Checks { .. } | Call::Learning { .. } | Call::Propose { .. } => {
            Some("control_unsupported")
        }
        Call::Inspect {}
        | Call::Preview { .. }
        | Call::Apply { .. }
        | Call::Start { .. }
        | Call::Settle { .. } => None,
    }
}

fn unsupported(error: &SdkError, newer: Option<&'static str>) -> Option<&'static str> {
    newer.filter(|_| matches!(error, SdkError::RemoteCall(RemoteCallErrorKind::Protocol)))
}

fn uncertain() -> Value {
    json!({"status":"uncertain"})
}

fn changed() -> Value {
    json!({"status":"changed"})
}

fn grant_revision(session: &Session) -> Result<NonZeroU64> {
    session
        .permissions
        .as_ref()
        .map(|grant| grant.grant_revision)
        .ok_or(Failure::Unsupported)
}

/// One exchange. After a sent confirmation every failure is uncertain.
async fn exchange(
    session: &mut Session,
    home: &Path,
    share: Option<NonZeroU64>,
    action: Call,
    limit: Option<Instant>,
) -> Result<Answer> {
    let grant = grant_revision(session)?;
    let start = Instant::now();
    let lease = session
        .expires
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let until = limit.map_or(lease, |limit| limit.min(lease));
    let writing = action.writes();
    let newer = newer(&action);
    let current = || {
        session.source.verify().is_ok()
            && session.binding.current(home)
            && session
                .grant_until
                .is_some_and(|until| until > Instant::now())
            && session.expires > Instant::now()
            && until > Instant::now()
    };
    if !current() {
        return Err(Failure::Expired);
    }
    let result = session
        .client
        .defense_if_current(&session.selection, grant, share, action, current)
        .await;
    let reply = match result {
        Ok(reply) => reply,
        Err(_) if writing => return Ok(Answer::Status(uncertain())),
        Err(error) => {
            if let Some(status) = unsupported(&error, newer) {
                return Ok(Answer::Status(json!({"status":status})));
            }
            return refused(session, error).await.map(Answer::Status);
        }
    };
    if reply.grant_revision != grant || share.is_some_and(|share| share != reply.sharing_revision) {
        return Ok(Answer::Status(if writing {
            uncertain()
        } else {
            changed()
        }));
    }
    Ok(Answer::Reply(Box::new(reply), start))
}

async fn refused(session: &mut Session, error: SdkError) -> Result<Value> {
    let missing = missing(&error);
    let failure = Failure::from(error);
    // A withdrawn grant still ends the login here.
    if matches!(failure, Failure::Denied | Failure::Unsupported) {
        session.refresh_permissions().await?;
    }
    match missing {
        Some(Missing::Function) => {
            session.defense.refused = Refusal::Explained;
            Ok(json!({"status":"not_offered"}))
        }
        Some(Missing::Sharing) => {
            let view = session.selection.presentation().ok_or(Failure::Changed)?;
            Ok(json!({
                "status":"not_shared",
                "instance":view.instance.key.instance_id.as_str(),
            }))
        }
        None => match failure {
            Failure::Denied | Failure::Unsupported | Failure::Invalid => {
                Ok(json!({"status":"unavailable"}))
            }
            failure => Err(failure),
        },
    }
}

/// End of the answer on this device.
fn deadline(
    session: &Session,
    reply: &Reply,
    expires: Timestamp,
    start: Instant,
) -> Result<Instant> {
    // A late answer closes this page only, never the login.
    let until = grant_deadline(start, reply.checked_at, expires)
        .map_err(|_| Failure::Page)?
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    if until <= Instant::now() {
        return Err(Failure::Page);
    }
    Ok(until)
}

fn millis(until: Instant) -> u128 {
    until.saturating_duration_since(Instant::now()).as_millis()
}

async fn open(session: &mut Session, home: &Path) -> Result<Value> {
    session.defense.visit = None;
    session.defense.board = None;
    session.defense.asked = None;
    session.defense.place = None;
    session.defense.desk = None;
    let (reply, start) = match exchange(session, home, None, Call::Inspect {}, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    session.defense.refused = Refusal::No;
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let Outcome::View { view } = reply.result else {
        return Err(Failure::Changed);
    };
    let AssistantDefenseView {
        assignments,
        choices,
        human_only,
    } = *view;
    let mut rows = Vec::with_capacity(assignments.len());
    for assignment in assignments {
        rows.push((token()?, assignment));
    }
    let shown: Vec<_> = rows
        .iter()
        .map(|(handle, row)| show_assignment(Some(handle), row))
        .collect();
    let processors: Vec<_> = choices.processors.iter().map(show_processor).collect();
    let data = json!({
        "status":"view", "writable":reply.writable, "valid_ms":millis(until),
        "assignments":shown, "human_only":human_only,
        "choices":{
            "rules":choices.rules, "classes":choices.classes,
            "sources":choices.sources, "processors":processors,
        },
    });
    session.defense.visit = Some(Visit {
        grant: reply.grant_revision,
        share: reply.sharing_revision,
        writable: reply.writable,
        rows,
        choices,
    });
    Ok(data)
}

async fn preview(session: &mut Session, home: &Path, wish: &Wish) -> Result<Value> {
    // Kept only if the form can go on. Otherwise the view opens again.
    let grant = grant_revision(session)?;
    let Some(visit) = session
        .defense
        .visit
        .take()
        .filter(|visit| visit.grant == grant)
    else {
        return Ok(changed());
    };
    if !visit.writable {
        return Err(Failure::Invalid);
    }
    let fresh = match exchange(session, home, None, Call::Inspect {}, None).await? {
        Answer::Reply(reply, _) => *reply,
        Answer::Status(status) => return Ok(status),
    };
    let Outcome::View { view } = fresh.result else {
        return Err(Failure::Changed);
    };
    if fresh.sharing_revision != visit.share || !fresh.writable {
        return Ok(changed());
    }
    let change = match visit.change(wish, &view, fresh.checked_at) {
        Ok(change) => change,
        Err(Refused::Changed) => return Ok(changed()),
        Err(Refused::Invalid) => return Err(Failure::Invalid),
    };
    let action = Call::Preview {
        change: change.clone(),
    };
    let (reply, start) = match exchange(session, home, Some(visit.share), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let (review, review_until) = match &reply.result {
        Outcome::Review {
            review,
            review_until,
        } => (review.clone(), *review_until),
        result => {
            if matches!(result, Outcome::Overlap { .. } | Outcome::Protected {}) {
                session.defense.visit = Some(visit);
            }
            return outcome(result);
        }
    };
    let until = deadline(session, &reply, reply.expires_at.min(review_until), start)?;
    let digest = proof(session, grant, visit.share, wish)?;
    let handle = token()?;
    let device = wish.needs_device();
    if device {
        let label = session.selection.presentation().ok_or(Failure::Changed)?;
        session
            .binding
            .reviews(
                home,
                vec![pairing::Review {
                    id: handle.clone(),
                    summary: format!(
                        "UIA {} · {} · Prüfsumme {}",
                        label.instance.key.instance_id.as_str(),
                        summary(&change),
                        digest.to_hex()
                    ),
                }],
            )
            .map_err(|_| Failure::Review)?;
    }
    let data = json!({
        "status":"review", "review":handle, "device":device,
        "change":visit.show_change(wish, &change),
        "fingerprint":digest.to_hex().to_string(), "valid_ms":millis(until),
    });
    session.defense.proposal = Some(Proposal {
        handle,
        digest,
        change,
        review,
        review_until,
        until,
        grant,
        share: visit.share,
        device,
    });
    session.defense.visit = Some(visit);
    Ok(data)
}

async fn apply(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    proposal: Proposal,
    review: &str,
    wish: &Wish,
) -> Result<Value> {
    session.defense.visit = None;
    let grant = grant_revision(session)?;
    if proposal.handle != review
        || proposal.grant != grant
        || proposal.device != wish.needs_device()
        || proposal.digest != proof(session, grant, proposal.share, wish)?
    {
        return Err(Failure::Review);
    }
    if proposal.until <= Instant::now() {
        return Err(Failure::Page);
    }
    if proposal.device {
        session
            .binding
            .authorize(home, review, access.code.as_deref().ok_or(Failure::Review)?)
            .map_err(|_| Failure::Review)?;
    }
    let action = Call::Apply {
        change: proposal.change,
        review: proposal.review,
        review_until: proposal.review_until,
    };
    match exchange(
        session,
        home,
        Some(proposal.share),
        action,
        Some(proposal.until),
    )
    .await?
    {
        Answer::Reply(reply, _) => outcome(&reply.result),
        Answer::Status(status) => Ok(status),
    }
}

/// Work that the effective duties of one assignment allow. The host decides
/// again for the exact finding.
fn offers(assignment: &Assignment) -> Vec<Offer> {
    let Some(grant) = &assignment.grant else {
        return Vec::new();
    };
    let has = |duty| grant.duties.contains(&duty);
    [
        (
            Offer::Assess,
            has(Duty::Orient) && assignment.processor.is_some(),
        ),
        (Offer::Recommend, has(Duty::Recommend)),
        (Offer::Analyze, has(Duty::Analyze)),
        (Offer::FindingRecord, has(Duty::Custody)),
        (Offer::DefenseAudit, has(Duty::Custody)),
        (
            Offer::SecondReview,
            has(Duty::Orient) || has(Duty::Recommend),
        ),
    ]
    .into_iter()
    .filter_map(|(offer, allowed)| allowed.then_some(offer))
    .collect()
}

/// Binds two reads by the revision of the grant and the covered rule, and only
/// if exactly one assignment fits. The revision in a finding is that of the
/// terms and not the one to expect.
fn covered(view: &AssistantDefenseView, row: &AssignedIncident) -> Option<Covered> {
    let mut hits = view.assignments.iter().filter(|assignment| {
        assignment
            .grant
            .as_ref()
            .is_some_and(|grant| grant.revision.get() == row.grant_revision)
            && harw_ops::dod_assignment::covered_rules(
                &assignment.scope.rules,
                &assignment.scope.classes,
            )
            .is_some_and(|rules| rules.contains(&row.rule))
    });
    match (hits.next(), hits.next()) {
        (Some(assignment), None) => Some(Covered {
            id: assignment.id.clone(),
            revision: assignment.revision,
            processor: assignment.processor.clone(),
            offers: offers(assignment),
        }),
        _ => None,
    }
}

impl Finding {
    fn new(handle: String, view: &AssistantDefenseView, row: &AssignedIncident) -> Self {
        Self {
            handle,
            rule: row.rule.clone(),
            terms: covered(view, row),
            finding_id: row.finding_id.clone(),
            sentinel: row.sentinel.clone(),
            sequence: row.sequence,
            record_digest: row.record_digest.clone(),
        }
    }

    fn offers(&self) -> &[Offer] {
        self.terms
            .as_ref()
            .map_or(&[], |terms| terms.offers.as_slice())
    }

    fn processor(&self) -> Option<&Processor> {
        self.terms
            .as_ref()
            .and_then(|terms| terms.processor.as_ref())
    }
}

impl Board {
    fn finding(&self, handle: &str) -> Option<&Finding> {
        self.findings.iter().find(|row| row.handle == handle)
    }

    fn reviewer(&self, handle: &str) -> Option<&Reviewer> {
        self.reviewers
            .as_ref()?
            .iter()
            .find(|row| row.handle == handle)
    }

    /// None if this work was not offered for the finding.
    fn work(&self, finding: &Finding, task: &Task) -> Option<AssistantDefenseWork> {
        let terms = finding
            .terms
            .as_ref()
            .filter(|terms| terms.offers.contains(&task.offer()))?;
        let kind = match task {
            Task::Assess {} => Kind::Assess {},
            Task::Recommend {} => Kind::Recommend {},
            Task::Analyze {} => Kind::Analyze {},
            Task::Collect { evidence } => Kind::Collect {
                evidence: *evidence,
            },
            Task::SecondReview {
                reviewer,
                max_tokens,
                wall_secs,
            } => Kind::SecondReview {
                reviewer: self.reviewer(reviewer)?.instance.clone(),
                max_tokens: *max_tokens,
                wall_secs: *wall_secs,
            },
        };
        let work = AssistantDefenseWork {
            id: terms.id.clone(),
            expected: terms.revision,
            finding_id: finding.finding_id.clone(),
            sentinel: finding.sentinel.clone(),
            sequence: finding.sequence,
            record_digest: finding.record_digest.clone(),
            kind,
        };
        work.valid().then_some(work)
    }

    /// Handles and rules only. No id and no revision reaches the browser.
    fn show(&self, writable: bool) -> Value {
        let findings: Vec<_> = self
            .findings
            .iter()
            .map(|row| {
                json!({
                    "finding":row.handle, "rule":row.rule, "work":row.offers(),
                    "processor":row.processor().map(show_processor),
                })
            })
            .collect();
        let reviewers = self.reviewers.as_ref().map(|rows| {
            rows.iter()
                .map(|row| json!({"reviewer":row.handle, "name":row.name}))
                .collect::<Vec<_>>()
        });
        json!({
            "status":"findings", "writable":writable, "valid_ms":millis(self.until),
            "findings":findings, "reviewers":reviewers,
        })
    }
}

impl Order {
    /// Exactly the previewed values, together with the work kept for its state.
    fn start(self) -> (Call, Asked) {
        let asked = Asked {
            work: self.work.clone(),
            grant: self.grant,
            share: self.share,
        };
        let action = Call::Start {
            work: self.work,
            review: self.review,
            review_until: self.review_until,
        };
        (action, asked)
    }
}

/// Reads the assignments and the live findings again.
async fn findings(session: &mut Session, home: &Path) -> Result<Value> {
    session.defense.visit = None;
    session.defense.board = None;
    session.defense.asked = None;
    session.defense.place = None;
    session.defense.desk = None;
    let (reply, start) = match exchange(session, home, None, Call::Inspect {}, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    session.defense.refused = Refusal::No;
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let Outcome::View { view } = reply.result else {
        return Err(Failure::Changed);
    };
    let Some((mut rows, ends)) = live(session, &view).await? else {
        return Ok(json!({"status":"findings_unavailable"}));
    };
    if !reply.writable {
        for terms in rows.iter_mut().filter_map(|row| row.terms.as_mut()) {
            terms.offers.clear();
        }
    }
    let second = rows
        .iter()
        .any(|row| row.offers().contains(&Offer::SecondReview));
    let board = Board {
        grant: reply.grant_revision,
        share: reply.sharing_revision,
        until: until.min(ends),
        findings: rows,
        reviewers: if second {
            reviewers(session, home).await?
        } else {
            None
        },
    };
    let data = board.show(reply.writable);
    session.defense.board = Some(board);
    Ok(data)
}

/// The current findings of this assistant and when the first of them ends.
/// None if the host did not release or confirm them, which is not "none".
async fn live(
    session: &mut Session,
    view: &AssistantDefenseView,
) -> Result<Option<(Vec<Finding>, Instant)>> {
    // Dropping the reader would retire the rows before they are matched.
    let Ok(reader) = session.client.open_dod_reader() else {
        return Ok(None);
    };
    let start = Instant::now();
    let snapshot = match reader.read_assignments().await {
        Ok(snapshot) => snapshot,
        Err(DodError::PeerRevoked) => return Err(Failure::Denied),
        Err(_) => return Ok(None),
    };
    if !snapshot.assignments_supported {
        return Ok(None);
    }
    // A grant change on the assistant channel invalidates the selection.
    session.refresh_permissions().await?;
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    let checked = Timestamp::from_second(snapshot.as_of_unix).map_err(|_| Failure::Changed)?;
    let mut until = start + LEASE;
    let mut rows = Vec::new();
    for row in snapshot.current_assignments() {
        if row.assistant_instance != label.instance.key.instance_id.as_str()
            || row.assistant_name != label.display_name
            || row.coordinator_epoch != label.instance.coordinator.epoch.get()
        {
            continue;
        }
        let expires = Timestamp::from_second(row.expires_unix).map_err(|_| Failure::Changed)?;
        // It ended on the way here.
        let Ok(end) = grant_deadline(start, checked, expires) else {
            continue;
        };
        until = until.min(end);
        rows.push(Finding::new(token()?, view, row));
    }
    Ok(Some((rows, until)))
}

/// The other assistants of the same owner. None if they could not be read. The
/// list for selecting an assistant stays as it is.
async fn reviewers(session: &mut Session, home: &Path) -> Result<Option<Vec<Reviewer>>> {
    let Some(mut roster) = Roster::start() else {
        return Ok(None);
    };
    let snapshots = loop {
        session.verify(home).await?;
        let Ok(page) = session.client.discover(roster.request()).await else {
            return Ok(None);
        };
        session.verify(home).await?;
        match roster.accept(page) {
            Ok(Some(rows)) => break rows,
            Ok(None) => {}
            Err(_) => return Ok(None),
        }
    };
    let own = &session
        .selection
        .presentation()
        .ok_or(Failure::Changed)?
        .instance
        .key;
    let mut rows = Vec::new();
    for row in snapshots {
        let key = row.instance.key;
        if key.instance_id != own.instance_id && key.scope == own.scope {
            rows.push(Reviewer {
                handle: token()?,
                instance: key.instance_id,
                name: row.display_name,
            });
        }
    }
    Ok(Some(rows))
}

/// The host preview of exactly one kind of work on one finding.
async fn ask(session: &mut Session, home: &Path, finding: &str, task: &Task) -> Result<Value> {
    session.defense.asked = None;
    let grant = grant_revision(session)?;
    let Some(board) = session
        .defense
        .board
        .take()
        .filter(|board| board.grant == grant && board.until > Instant::now())
    else {
        return Ok(changed());
    };
    let row = board.finding(finding).ok_or(Failure::Invalid)?;
    let work = board.work(row, task).ok_or(Failure::Invalid)?;
    let action = Call::Ask { work: work.clone() };
    let (reply, start) = match exchange(session, home, Some(board.share), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let (review, review_until) = match &reply.result {
        Outcome::Review {
            review,
            review_until,
        } => (review.clone(), *review_until),
        result => {
            // The same work is already open. Nothing new was stored.
            if matches!(result, Outcome::Work { .. }) {
                session.defense.asked = Some(Asked {
                    work,
                    grant,
                    share: board.share,
                });
            }
            return outcome(result);
        }
    };
    let until = deadline(session, &reply, reply.expires_at.min(review_until), start)?;
    let digest = work_proof(session, grant, board.share, finding, task)?;
    let handle = token()?;
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    session
        .binding
        .reviews(
            home,
            vec![pairing::Review {
                id: handle.clone(),
                summary: format!(
                    "UIA {} · {} · Prüfsumme {}",
                    label.instance.key.instance_id.as_str(),
                    task.summary(),
                    digest.to_hex()
                ),
            }],
        )
        .map_err(|_| Failure::Review)?;
    let reviewer = match task {
        Task::SecondReview { reviewer, .. } => board.reviewer(reviewer).map(|row| &row.name),
        Task::Assess {} | Task::Recommend {} | Task::Analyze {} | Task::Collect { .. } => None,
    };
    let data = json!({
        "status":"work_review", "review":handle, "device":true,
        "finding":finding, "rule":row.rule, "work":task,
        "processor":row.processor().map(show_processor), "reviewer":reviewer,
        "fingerprint":digest.to_hex().to_string(), "valid_ms":millis(until),
    });
    session.defense.order = Some(Order {
        handle,
        digest,
        work,
        review,
        review_until,
        until,
        grant,
        share: board.share,
    });
    session.defense.board = Some(board);
    Ok(data)
}

/// Sends the previewed work once. Afterwards only its state can be asked for.
async fn start_work(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    order: Order,
    review: &str,
    (finding, task): (&str, &Task),
) -> Result<Value> {
    session.defense.board = None;
    let grant = grant_revision(session)?;
    if order.handle != review
        || order.grant != grant
        || order.digest != work_proof(session, grant, order.share, finding, task)?
    {
        return Err(Failure::Review);
    }
    if order.until <= Instant::now() {
        return Err(Failure::Page);
    }
    session
        .binding
        .authorize(home, review, access.code.as_deref().ok_or(Failure::Review)?)
        .map_err(|_| Failure::Review)?;
    let (share, until) = (order.share, order.until);
    let (action, asked) = order.start();
    session.defense.asked = Some(asked);
    match exchange(session, home, Some(share), action, Some(until)).await? {
        Answer::Reply(reply, _) => Ok(outcome(&reply.result).unwrap_or_else(|_| work_lost())),
        // A failed write has no other answer than an uncertain one.
        Answer::Status(_) => Ok(work_lost()),
    }
}

/// Asks again and never starts. A review in the answer is dropped, because it
/// would be for new work.
async fn work_state(session: &mut Session, home: &Path) -> Result<Value> {
    let grant = grant_revision(session)?;
    let Some(asked) = session
        .defense
        .asked
        .as_ref()
        .filter(|asked| asked.grant == grant)
    else {
        return Ok(changed());
    };
    let share = asked.share;
    let action = Call::Ask {
        work: asked.work.clone(),
    };
    match exchange(session, home, Some(share), action, None).await? {
        Answer::Reply(reply, _) => match &reply.result {
            Outcome::Review { .. } => Ok(json!({"status":"work_not_open"})),
            result => outcome(result),
        },
        Answer::Status(status) => Ok(status),
    }
}

fn work_lost() -> Value {
    json!({"status":"work_lost"})
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Part {
    Checks,
    Learning,
}

/// Reads the assignment and then one part of it. Every settled change of what
/// was learned moves the revision, so none from before is used.
async fn read(session: &mut Session, home: &Path, assignment: String, part: Part) -> Result<Value> {
    let grant = grant_revision(session)?;
    let place = session.defense.place.take();
    let visit = session.defense.visit.take();
    session.defense.board = None;
    session.defense.asked = None;
    session.defense.desk = None;
    let id = visit
        .filter(|visit| visit.grant == grant)
        .and_then(|visit| visit.row(&assignment).map(|row| row.id.clone()))
        .or_else(|| {
            place
                .filter(|place| place.handle == assignment)
                .map(|place| place.id)
        });
    let Some(id) = id else {
        return Ok(changed());
    };
    session.defense.place = Some(Place {
        handle: assignment.clone(),
        id: id.clone(),
    });
    let fresh = match exchange(session, home, None, Call::Inspect {}, None).await? {
        Answer::Reply(reply, _) => *reply,
        Answer::Status(status) => return Ok(status),
    };
    let Outcome::View { view } = fresh.result else {
        return Err(Failure::Changed);
    };
    if !fresh.writable {
        return Ok(json!({"status":"control_read_only"}));
    }
    let Some(row) = view.assignments.iter().find(|row| row.id == id) else {
        return Ok(changed());
    };
    let (share, revision) = (fresh.sharing_revision, row.revision);
    let expected = revision;
    let action = match part {
        Part::Checks => Call::Checks { id, expected },
        Part::Learning => Call::Learning { id, expected },
    };
    let (reply, start) = match exchange(session, home, Some(share), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let sheet = match (part, reply.result) {
        (Part::Checks, Outcome::Checks { checks }) => Sheet::Checks(checks),
        (Part::Learning, Outcome::Learning { learning }) => {
            let handles = Handles::new(&learning)?;
            Sheet::Learning(learning, handles)
        }
        (_, result) => return outcome(&result),
    };
    let mut data = sheet.show();
    data["assignment"] = json!(assignment);
    data["valid_ms"] = json!(millis(until));
    session.defense.desk = Some(Desk {
        grant,
        share,
        until,
        revision,
        sheet,
    });
    Ok(data)
}

/// The host preview of exactly one change. It writes nothing.
async fn propose(session: &mut Session, home: &Path, control: &Control) -> Result<Value> {
    let grant = grant_revision(session)?;
    let desk = session.defense.desk.take();
    let place = session.defense.place.as_ref();
    let (Some(desk), Some(place)) = (
        desk.filter(|desk| desk.grant == grant && desk.until > Instant::now()),
        place,
    ) else {
        return Ok(changed());
    };
    let handle = place.handle.clone();
    let kind = desk.sheet.kind(control).ok_or(Failure::Invalid)?;
    let host = HostControl {
        id: place.id.clone(),
        expected: desk.revision,
        kind,
    };
    if !host.valid() {
        return Err(Failure::Invalid);
    }
    let action = Call::Propose {
        control: host.clone(),
    };
    let (reply, start) = match exchange(session, home, Some(desk.share), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let (review, review_until, ends, replaces, removed) = match &reply.result {
        Outcome::Proposed {
            review,
            review_until,
            until,
            replaces,
            removed,
        } => (review.clone(), *review_until, *until, *replaces, *removed),
        Outcome::Missing { reasons } => return Ok(control_missing(reasons)),
        result => return outcome(result),
    };
    let until = deadline(session, &reply, reply.expires_at.min(review_until), start)?;
    let digest = control_proof(
        session,
        grant,
        desk.share,
        (&handle, desk.revision),
        control,
    )?;
    let token = token()?;
    let device = control.needs_device();
    if device {
        let label = session.selection.presentation().ok_or(Failure::Changed)?;
        session
            .binding
            .reviews(
                home,
                vec![pairing::Review {
                    id: token.clone(),
                    summary: format!(
                        "UIA {} · {} · Prüfsumme {}",
                        label.instance.key.instance_id.as_str(),
                        control.summary(ends),
                        digest.to_hex()
                    ),
                }],
            )
            .map_err(|_| Failure::Review)?;
    }
    let data = json!({
        "status":"control_review", "review":token, "device":device, "assignment":handle,
        "control":control, "about":desk.sheet.about(control),
        "until":show_ending(ends),
        "replaces":replaces, "removed":removed,
        "fingerprint":digest.to_hex().to_string(), "valid_ms":millis(until),
    });
    session.defense.motion = Some(Motion {
        handle: token,
        digest,
        control: host,
        review,
        review_until,
        until,
        grant,
        share: desk.share,
        device,
    });
    session.defense.desk = Some(desk);
    Ok(data)
}

/// Sends the proposed change once. Whatever becomes of the answer, only a new
/// read follows.
async fn settle(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    motion: Motion,
    review: &str,
    control: &Control,
) -> Result<Value> {
    session.defense.desk = None;
    let grant = grant_revision(session)?;
    let place = session.defense.place.as_ref().ok_or(Failure::Review)?;
    let shown = (place.handle.as_str(), motion.control.expected);
    if motion.handle != review
        || motion.grant != grant
        || motion.device != control.needs_device()
        || motion.digest != control_proof(session, grant, motion.share, shown, control)?
    {
        return Err(Failure::Review);
    }
    if motion.until <= Instant::now() {
        return Err(Failure::Page);
    }
    if motion.device {
        session
            .binding
            .authorize(home, review, access.code.as_deref().ok_or(Failure::Review)?)
            .map_err(|_| Failure::Review)?;
    }
    let (share, until) = (motion.share, motion.until);
    let answer = exchange(session, home, Some(share), motion.settle(), Some(until)).await?;
    Ok(settled(&answer))
}

impl Motion {
    /// Exactly the proposed control with its review. Nothing is left to send it
    /// a second time.
    fn settle(self) -> Call {
        Call::Settle {
            control: self.control,
            review: self.review,
            review_until: self.review_until,
        }
    }
}

/// Every answer that does not name the result may hide a stored change.
fn settled(answer: &Answer) -> Value {
    let lost = || json!({"status":"control_lost"});
    match answer {
        Answer::Reply(reply, _) => match &reply.result {
            Outcome::Settled { replay } => json!({"status":"settled", "replay":replay}),
            Outcome::Missing { reasons } => control_missing(reasons),
            result @ (Outcome::Conflict {} | Outcome::Protected {}) => {
                outcome(result).unwrap_or_else(|_| lost())
            }
            _ => lost(),
        },
        // A failed write has no other answer than an uncertain one.
        Answer::Status(_) => lost(),
    }
}

fn control_missing(reasons: &[Reason]) -> Value {
    json!({"status":"control_missing", "reasons":reasons})
}

/// Like [`proof`], for a change of one shown assignment.
fn control_proof(
    session: &Session,
    grant: NonZeroU64,
    share: NonZeroU64,
    (assignment, revision): (&str, NonZeroU64),
    control: &Control,
) -> Result<blake3::Hash> {
    let bytes = serde_json::to_vec(&(
        "web/defense-control/v1",
        &session.binding,
        &session.selected,
        grant,
        share,
        assignment,
        revision,
        control,
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(blake3::hash(&Zeroizing::new(bytes)))
}

fn handles<T>(rows: Option<&Vec<T>>) -> Result<Vec<String>> {
    rows.into_iter().flatten().map(|_| token()).collect()
}

/// The row behind a handle of the same list.
fn named<'r, T>(handles: &[String], rows: Option<&'r Vec<T>>, handle: &str) -> Option<&'r T> {
    let at = handles.iter().position(|known| known == handle)?;
    rows?.get(at)
}

impl Handles {
    fn new(learning: &Learning) -> Result<Self> {
        Ok(Self {
            decisions: handles(learning.decisions.as_ref())?,
            answers: handles(learning.answers.as_ref())?,
            suggestions: handles(learning.suggestions.as_ref())?,
            lessons: learning
                .fields
                .iter()
                .map(|field| handles(field.lessons.as_ref()))
                .collect::<Result<_>>()?,
        })
    }

    fn decision<'l>(&self, learning: &'l Learning, handle: &str) -> Option<&'l Decision> {
        named(&self.decisions, learning.decisions.as_ref(), handle)
    }

    fn suggestion<'l>(&self, learning: &'l Learning, handle: &str) -> Option<&'l Suggestion> {
        named(&self.suggestions, learning.suggestions.as_ref(), handle)
    }

    fn lesson<'l>(
        &self,
        learning: &'l Learning,
        handle: &str,
    ) -> Option<(&'l Learned, &'l Lesson)> {
        learning
            .fields
            .iter()
            .zip(&self.lessons)
            .find_map(|(field, handles)| {
                named(handles, field.lessons.as_ref(), handle).map(|lesson| (field, lesson))
            })
    }
}

/// Whether the host could accept anything beside taking something back.
fn may_add(learning: &Learning) -> bool {
    !learning.missing.iter().any(|reason| {
        matches!(
            reason,
            Reason::OtherDevice | Reason::LearnDuty | Reason::LeadingRuleOnly
        )
    })
}

/// A phone shares no chat state.
fn reads_sessions(permitted: &Permitted) -> bool {
    permitted.session
        && permitted
            .sources
            .iter()
            .any(|row| row.kind == EndpointKind::Server)
}

fn listed(learning: &Learning, field: Field) -> Option<&Learned> {
    learning.fields.iter().find(|row| row.field == field)
}

/// A field that can take something new.
fn open_field(learning: &Learning, field: Field) -> Option<&Learned> {
    listed(learning, field).filter(|row| row.active && !row.pinned)
}

/// The host change for one offered control. None if the page never offered it.
/// The host decides about it again.
fn check_kind(checks: &Checks, control: &Control) -> Option<ControlKind> {
    match control {
        Control::WithdrawChecks {} => {
            (checks.state != ChecksState::NotAllowed).then_some(ControlKind::WithdrawChecks {})
        }
        Control::AllowChecks {
            sources,
            session,
            status,
            progress,
            max_queries,
            max_secs,
            budget,
            capture,
            escalate,
        } => {
            let permitted = checks.permitted.as_ref()?;
            let open = checks
                .missing
                .iter()
                .all(|reason| *reason == Reason::PermissionChanged);
            let known = |position: &u8| {
                permitted
                    .sources
                    .iter()
                    .any(|row| row.position == *position)
            };
            let offered = open
                && sources.iter().all(known)
                && (!session || reads_sessions(permitted))
                && (!status || permitted.status)
                && (!progress || permitted.progress)
                && (!capture || permitted.capture);
            offered.then(|| ControlKind::AllowChecks {
                limits: CheckLimits {
                    permission: permitted.revision,
                    sources: sources.clone(),
                    session: *session,
                    status: *status,
                    progress: *progress,
                    max_queries: *max_queries,
                    max_secs: *max_secs,
                    budget: *budget,
                    capture: *capture,
                    escalate: *escalate,
                },
            })
        }
        _ => None,
    }
}

fn learning_kind(learning: &Learning, handles: &Handles, control: &Control) -> Option<ControlKind> {
    let kind =
        match control {
            Control::AllowChecks { .. } | Control::WithdrawChecks {} => return None,
            Control::EnableField { field } => listed(learning, *field)
                .is_none()
                .then_some(ControlKind::EnableField { field: *field })?,
            Control::DisableField { field } => listed(learning, *field)
                .map(|row| ControlKind::DisableField { field: row.field })?,
            Control::ClearField { field } => {
                listed(learning, *field).map(|row| ControlKind::ClearField { field: row.field })?
            }
            Control::PinField { field } => open_field(learning, *field)
                .map(|row| ControlKind::PinField { field: row.field })?,
            Control::UnpinField { field } => listed(learning, *field)
                .filter(|row| row.active && row.pinned)
                .map(|row| ControlKind::UnpinField { field: row.field })?,
            Control::Observe {
                decision,
                field,
                value,
            } => {
                let decision = handles
                    .decision(learning, decision)
                    .filter(|row| row.usage != Use::Ignore)?;
                // Without the current observations nobody knows what a new one
                // would replace.
                let shown = open_field(learning, *field)
                    .filter(|row| field.accepts(*value) && !row.field.holds_lessons())?
                    .observations
                    .as_ref()?;
                let current = shown.iter().find(|row| row.receipt == decision.receipt);
                if current.is_some_and(|row| row.value == *value) {
                    return None;
                }
                ControlKind::Observe {
                    receipt: decision.receipt.clone(),
                    field: *field,
                    value: *value,
                    replaces: current.map(|row| row.id.clone()),
                }
            }
            Control::UseDecision { decision, usage } => handles
                .decision(learning, decision)
                .filter(|row| row.usage != *usage)
                .map(|row| ControlKind::UseDecision {
                    receipt: row.receipt.clone(),
                    usage: *usage,
                })?,
            Control::LearnAnswer { answer } => {
                named(&handles.answers, learning.answers.as_ref(), answer).map(|row| {
                    ControlKind::LearnAnswer {
                        receipt: row.receipt.clone(),
                    }
                })?
            }
            Control::AcceptLesson {
                suggestion,
                wording,
            } => handles
                .suggestion(learning, suggestion)
                .filter(|row| wording.is_none() || row.state != Standing::UpdatesAccepted)
                .map(|row| ControlKind::AcceptLesson {
                    incident: row.lesson.incident.clone(),
                    candidate: row.lesson.id.clone(),
                    wording: wording.clone(),
                })?,
            Control::DeclineLesson { suggestion } => handles
                .suggestion(learning, suggestion)
                .filter(|row| row.state == Standing::Open)
                .map(|row| ControlKind::DeclineLesson {
                    incident: row.lesson.incident.clone(),
                    candidate: row.lesson.id.clone(),
                })?,
            Control::RewordLesson { lesson, wording } => handles
                .lesson(learning, lesson)
                .filter(|(field, row)| {
                    field.active && !field.pinned && (wording.is_some() || row.own_text)
                })
                .map(|(_, row)| ControlKind::RewordLesson {
                    lesson: row.id.clone(),
                    wording: wording.clone(),
                })?,
            Control::RemoveLesson { lesson } => {
                handles
                    .lesson(learning, lesson)
                    .map(|(_, row)| ControlKind::RemoveLesson {
                        lesson: row.id.clone(),
                    })?
            }
        };
    (kind.shrinks() || may_add(learning)).then_some(kind)
}

fn show_source(row: &CheckSource) -> Value {
    json!({"position":row.position, "kind":row.kind, "display_name":row.display_name})
}

fn show_ending(end: Option<Timestamp>) -> Value {
    show_end(json!({}), end.unwrap_or(Timestamp::MAX))
}

/// What a lesson says and on what it rests. Own words only as a fact.
fn show_lesson(row: &Lesson) -> Value {
    json!({
        "lesson":row.lesson, "sources":row.sources, "conflicts":row.conflicts,
        "incomplete":row.incomplete, "confidence":row.confidence, "own_text":row.own_text,
    })
}

fn show_checks(checks: &Checks) -> Value {
    let permitted = checks.permitted.as_ref();
    let current = checks.current.as_ref().map(|row| {
        let limits = &row.limits;
        json!({
            "limits":{
                "sources":limits.sources, "session":limits.session, "status":limits.status,
                "progress":limits.progress, "max_queries":limits.max_queries,
                "max_secs":limits.max_secs, "budget":limits.budget,
                "capture":limits.capture, "escalate":limits.escalate,
            },
            "end":show_ending(row.until),
        })
    });
    // Positions name a source only under exactly the same permission.
    let same = checks
        .current
        .as_ref()
        .zip(permitted)
        .is_some_and(|(row, permitted)| row.limits.permission == permitted.revision);
    json!({
        "status":"checks", "state":checks.state, "current":current, "same_permission":same,
        "permitted":permitted.map(|row| json!({
            "sources":row.sources.iter().map(show_source).collect::<Vec<_>>(),
            "session":row.session, "status":row.status, "progress":row.progress,
            "capture":row.capture, "end":show_ending(row.until),
        })),
        "started_24h":checks.started_24h, "missing":checks.missing,
    })
}

/// `null` is unknown or not shown and never an empty list.
fn show_learning(learning: &Learning, handles: &Handles) -> Value {
    let decided = |receipt: &str| {
        learning
            .decisions
            .iter()
            .flatten()
            .zip(&handles.decisions)
            .find(|(row, _)| row.receipt == receipt)
            .map(|(_, handle)| handle)
    };
    let fields: Vec<_> = learning
        .fields
        .iter()
        .zip(&handles.lessons)
        .map(|(row, lessons)| {
            let observations = row.observations.as_ref().map(|rows| {
                rows.iter()
                    .map(|row| {
                        json!({
                            "decision":decided(&row.receipt), "value":row.value,
                            "decided_unix":row.decided_unix,
                        })
                    })
                    .collect::<Vec<_>>()
            });
            let lessons = row.lessons.as_ref().map(|rows| {
                rows.iter()
                    .zip(lessons)
                    .map(|(row, handle)| {
                        let mut value = show_lesson(row);
                        value["handle"] = json!(handle);
                        value
                    })
                    .collect::<Vec<_>>()
            });
            json!({
                "field":row.field, "active":row.active, "pinned":row.pinned,
                "end":show_ending(row.until), "observations":observations, "lessons":lessons,
            })
        })
        .collect();
    let decisions = learning.decisions.as_ref().map(|rows| {
        rows.iter()
            .zip(&handles.decisions)
            .map(|(row, handle)| {
                json!({
                    "decision":handle, "answer":row.answer, "decided_unix":row.decided_unix,
                    "usage":row.usage, "own_text":row.own_text,
                })
            })
            .collect::<Vec<_>>()
    });
    let answers = learning.answers.as_ref().map(|rows| {
        rows.iter()
            .zip(&handles.answers)
            .map(|(row, handle)| {
                json!({"answer":handle, "choice":row.answer, "decided_unix":row.decided_unix})
            })
            .collect::<Vec<_>>()
    });
    let suggestions = learning.suggestions.as_ref().map(|rows| {
        rows.iter()
            .zip(&handles.suggestions)
            .map(|(row, handle)| {
                let mut value = show_lesson(&row.lesson);
                value["suggestion"] = json!(handle);
                value["state"] = json!(row.state);
                value
            })
            .collect::<Vec<_>>()
    });
    json!({
        "status":"learning", "fields":fields, "decisions":decisions, "answers":answers,
        "suggestions":suggestions, "omitted":learning.omitted,
        "others_hidden":learning.others_hidden, "missing":learning.missing,
    })
}

impl Sheet {
    fn show(&self) -> Value {
        match self {
            Self::Checks(checks) => show_checks(checks),
            Self::Learning(learning, handles) => show_learning(learning, handles),
        }
    }

    fn kind(&self, control: &Control) -> Option<ControlKind> {
        match self {
            Self::Checks(checks) => check_kind(checks, control),
            Self::Learning(learning, handles) => learning_kind(learning, handles, control),
        }
    }

    /// What the change concerns, as it was read. The page shows only this and
    /// never its own memory.
    fn about(&self, control: &Control) -> Value {
        let (learning, handles) = match self {
            Self::Learning(learning, handles) => (learning, handles),
            Self::Checks(checks) => {
                let Control::AllowChecks { sources, .. } = control else {
                    return json!({});
                };
                let rows: Vec<_> = checks
                    .permitted
                    .iter()
                    .flat_map(|permitted| &permitted.sources)
                    .filter(|row| sources.contains(&row.position))
                    .map(show_source)
                    .collect();
                return json!({"sources":rows});
            }
        };
        let decided =
            |row: &Decision| json!({"choice":row.answer, "decided_unix":row.decided_unix});
        let about = match control {
            Control::Observe {
                decision, field, ..
            } => handles.decision(learning, decision).map(|row| {
                let previous = listed(learning, *field)
                    .and_then(|field| field.observations.as_ref())
                    .and_then(|rows| rows.iter().find(|shown| shown.receipt == row.receipt))
                    .map(|shown| shown.value);
                json!({"answer":decided(row), "previous":previous})
            }),
            Control::UseDecision { decision, .. } => handles
                .decision(learning, decision)
                .map(|row| json!({"answer":decided(row), "previous":row.usage})),
            Control::LearnAnswer { answer } => {
                named(&handles.answers, learning.answers.as_ref(), answer).map(
                    |row| json!({"answer":{"choice":row.answer, "decided_unix":row.decided_unix}}),
                )
            }
            Control::AcceptLesson { suggestion, .. } | Control::DeclineLesson { suggestion } => {
                handles
                    .suggestion(learning, suggestion)
                    .map(|row| json!({"lesson":show_lesson(&row.lesson)}))
            }
            Control::RewordLesson { lesson, .. } | Control::RemoveLesson { lesson } => handles
                .lesson(learning, lesson)
                .map(|(_, row)| json!({"lesson":show_lesson(row)})),
            Control::AllowChecks { .. }
            | Control::WithdrawChecks {}
            | Control::EnableField { .. }
            | Control::DisableField { .. }
            | Control::PinField { .. }
            | Control::UnpinField { .. }
            | Control::ClearField { .. } => None,
        };
        about.unwrap_or_else(|| json!({}))
    }
}

/// Like [`proof`], for work on one shown finding.
fn work_proof(
    session: &Session,
    grant: NonZeroU64,
    share: NonZeroU64,
    finding: &str,
    task: &Task,
) -> Result<blake3::Hash> {
    let bytes = serde_json::to_vec(&(
        "web/defense-work/v1",
        &session.binding,
        &session.selected,
        grant,
        share,
        finding,
        task,
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(blake3::hash(&Zeroizing::new(bytes)))
}

/// Binds the confirmation to this login, selection, grant, release and change.
fn proof(
    session: &Session,
    grant: NonZeroU64,
    share: NonZeroU64,
    wish: &Wish,
) -> Result<blake3::Hash> {
    let bytes = serde_json::to_vec(&(
        "web/defense/v1",
        &session.binding,
        &session.selected,
        grant,
        share,
        wish,
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(blake3::hash(&Zeroizing::new(bytes)))
}

/// Shown on the enrolled device next to the checksum. Names stay in the page.
fn summary(change: &Change) -> String {
    let end = |end: Timestamp| {
        if end == Timestamp::MAX {
            "bis zum Widerruf".to_owned()
        } else {
            format!("bis {end}")
        }
    };
    match change {
        Change::Assign {
            id,
            scope,
            expires_at,
            ..
        } => format!(
            "Serverschutz, {}: Regeln {}, Befundarten {}, Quellen {} · {} · beendet bisherige Aufgaben",
            if id.is_some() {
                "Bedingungen ersetzen"
            } else {
                "neue Zuweisung"
            },
            scope.rules.len(),
            scope.classes.len(),
            if scope.sources.is_empty() {
                "alle".to_owned()
            } else {
                scope.sources.len().to_string()
            },
            end(*expires_at)
        ),
        Change::Grant {
            duties, expires_at, ..
        } => format!(
            "Serverschutz, Aufgaben ersetzen: {} · {}",
            duties.len(),
            end(*expires_at)
        ),
        Change::Revoke { .. } => "Serverschutz, alle Aufgaben entziehen".to_owned(),
        Change::Unassign { .. } => "Serverschutz, Zuweisung beenden".to_owned(),
    }
}

/// Final answers of the host. No assignment id reaches the browser.
fn outcome(result: &Outcome) -> Result<Value> {
    Ok(match result {
        Outcome::Applied { assignment, replay } => json!({
            "status":"applied", "replay":replay,
            "assignment":assignment.as_deref().map(|row| show_assignment(None, row)),
        }),
        Outcome::Overlap { display_name, .. } => {
            json!({"status":"overlap", "display_name":display_name})
        }
        Outcome::Conflict {} => json!({"status":"conflict"}),
        Outcome::Protected {} => json!({"status":"protected"}),
        Outcome::Work { state } => json!({"status":"work", "state":state}),
        // Answers that are shown elsewhere, or to requests never sent here.
        Outcome::View { .. }
        | Outcome::Review { .. }
        | Outcome::Checks { .. }
        | Outcome::Learning { .. }
        | Outcome::Proposed { .. }
        | Outcome::Settled { .. }
        | Outcome::Missing { .. } => return Err(Failure::Changed),
    })
}

/// `Timestamp::MAX` is reserved for an end by revocation and never shown as a
/// date.
fn show_end(mut value: Value, end: Timestamp) -> Value {
    if end == Timestamp::MAX {
        value["until_revoked"] = json!(true);
    } else {
        value["expires_at"] = json!(end.to_string());
    }
    value
}

fn show_scope(scope: &Scope) -> Value {
    json!({"rules":scope.rules, "classes":scope.classes, "sources":scope.sources})
}

fn show_processor(processor: &Processor) -> Value {
    json!({
        "route":processor.route, "model":processor.model, "destination":processor.destination,
    })
}

fn show_assignment(handle: Option<&String>, row: &Assignment) -> Value {
    let grant = row
        .grant
        .as_ref()
        .map(|grant| show_end(json!({"duties":grant.duties}), grant.expires_at));
    show_end(
        json!({
            "assignment":handle, "revision":row.revision.to_string(),
            "scope":show_scope(&row.scope), "policy":row.policy,
            "processor":row.processor.as_ref().map(show_processor), "grant":grant,
        }),
        row.expires_at,
    )
}

/// Why a wish has no host action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Refused {
    Changed,
    Invalid,
}

fn needs_limits(duty: Duty) -> bool {
    match duty {
        Duty::Notify | Duty::Correlate | Duty::Diagnose | Duty::ChatEvidence | Duty::Custody => {
            true
        }
        Duty::Orient | Duty::Recommend | Duty::Analyze | Duty::Recover | Duty::Learn => false,
    }
}

/// Whole seconds after the host's own check. The host refuses any other end.
fn end(checked: Timestamp, lifetime: u32) -> std::result::Result<Timestamp, Refused> {
    if lifetime == 0 {
        return Err(Refused::Invalid);
    }
    checked
        .as_second()
        .checked_add(i64::from(lifetime))
        .and_then(|second| Timestamp::from_second(second).ok())
        .ok_or(Refused::Invalid)
}

impl Visit {
    fn row(&self, handle: &str) -> Option<&Assignment> {
        self.rows
            .iter()
            .find(|(token, _)| token == handle)
            .map(|(_, row)| row)
    }

    /// The host action against a fresh read, never merged with it.
    fn change(
        &self,
        wish: &Wish,
        fresh: &AssistantDefenseView,
        checked: Timestamp,
    ) -> std::result::Result<Change, Refused> {
        let current = |handle: &str| {
            let shown = self.row(handle).ok_or(Refused::Invalid)?;
            fresh
                .assignments
                .iter()
                .find(|row| row.id == shown.id && row.revision == shown.revision)
                .ok_or(Refused::Changed)
        };
        match wish {
            Wish::Assign {
                assignment,
                scope,
                policy,
                processor,
                lifetime_secs,
            } => {
                let row = assignment.as_deref().map(current).transpose()?;
                if !scope.valid() || !policy.valid() || policy.retain_secs == Some(0) {
                    return Err(Refused::Invalid);
                }
                let old = row.map(|row| &row.scope);
                let known = |rows: &[String], offered: &[String], kept: Option<&[String]>| {
                    rows.iter().all(|row| {
                        offered.contains(row) || kept.is_some_and(|kept| kept.contains(row))
                    })
                };
                let offered = |choices: &Choices| {
                    known(
                        &scope.rules,
                        &choices.rules,
                        old.map(|old| old.rules.as_slice()),
                    ) && known(
                        &scope.classes,
                        &choices.classes,
                        old.map(|old| old.classes.as_slice()),
                    ) && known(
                        &scope.sources,
                        &choices.sources,
                        old.map(|old| old.sources.as_slice()),
                    )
                };
                if !offered(&self.choices) {
                    return Err(Refused::Invalid);
                }
                if !offered(&fresh.choices) {
                    return Err(Refused::Changed);
                }
                let processor = match processor {
                    None => None,
                    Some(_) if policy.max_tokens == 0 => return Err(Refused::Invalid),
                    Some(index) => {
                        let shown = self
                            .choices
                            .processors
                            .get(usize::from(*index))
                            .ok_or(Refused::Invalid)?;
                        if !fresh.choices.processors.contains(shown) {
                            return Err(Refused::Changed);
                        }
                        Some(shown.clone())
                    }
                };
                Ok(Change::Assign {
                    id: row.map(|row| row.id.clone()),
                    expected: row.map_or(0, |row| row.revision.get()),
                    scope: scope.clone(),
                    policy: policy.clone(),
                    processor,
                    expires_at: lifetime_secs
                        .map_or(Ok(Timestamp::MAX), |lifetime| end(checked, lifetime))?,
                })
            }
            Wish::Grant {
                assignment,
                duties,
                lifetime_secs,
            } => {
                let row = current(assignment)?;
                let repeated = duties
                    .iter()
                    .enumerate()
                    .any(|(at, duty)| duties.iter().take(at).any(|other| other == duty));
                if repeated || row.policy.is_none() && duties.iter().any(|duty| needs_limits(*duty))
                {
                    return Err(Refused::Invalid);
                }
                // A right never outlives its assignment.
                let expires_at = match lifetime_secs {
                    Some(lifetime) => end(checked, *lifetime)?.min(row.expires_at),
                    None => row.expires_at,
                };
                let retained = row
                    .policy
                    .as_ref()
                    .filter(|_| duties.contains(&Duty::Learn))
                    .and_then(|policy| policy.retain_secs);
                if let Some(keep) = retained
                    && expires_at > end(checked, keep)?
                {
                    return Err(Refused::Invalid);
                }
                Ok(Change::Grant {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                    duties: duties.clone(),
                    expires_at,
                })
            }
            Wish::Revoke { assignment } => {
                let row = current(assignment)?;
                if row.grant.is_none() {
                    return Err(Refused::Invalid);
                }
                Ok(Change::Revoke {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                })
            }
            Wish::Unassign { assignment } => {
                let row = current(assignment)?;
                Ok(Change::Unassign {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                })
            }
        }
    }

    /// Exactly the previewed change, with the handle in place of the id.
    fn show_change(&self, wish: &Wish, change: &Change) -> Value {
        let handle = match wish {
            Wish::Assign { assignment, .. } => assignment.as_ref(),
            Wish::Grant { assignment, .. }
            | Wish::Revoke { assignment }
            | Wish::Unassign { assignment } => Some(assignment),
        };
        match change {
            Change::Assign {
                scope,
                policy,
                processor,
                expires_at,
                ..
            } => show_end(
                json!({
                    "kind":"assign", "assignment":handle, "scope":show_scope(scope),
                    "policy":policy, "processor":processor.as_ref().map(show_processor),
                }),
                *expires_at,
            ),
            Change::Grant {
                duties, expires_at, ..
            } => show_end(
                json!({"kind":"grant", "assignment":handle, "duties":duties}),
                *expires_at,
            ),
            Change::Revoke { .. } => json!({"kind":"revoke", "assignment":handle}),
            Change::Unassign { .. } => json!({"kind":"unassign", "assignment":handle}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harwness_sdk::{AssistantDefenseGrant, AssistantHumanAction};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    const DAY: u32 = 86_400;

    fn policy() -> Value {
        json!({
            "cadence_secs":3600, "max_runs":24, "max_tokens":0, "concurrency":1,
            "contact":{"min_interval_secs":3600, "severity_floor":"medium"},
        })
    }

    fn assign(assignment: Value, rules: &[&str], lifetime: Option<u32>) -> Value {
        json!({
            "kind":"assign", "assignment":assignment, "scope":{"rules":rules},
            "policy":policy(), "lifetime_secs":lifetime,
        })
    }

    fn grant(duties: &[&str], lifetime: Option<u32>) -> Value {
        json!({
            "kind":"grant", "assignment":"handle", "duties":duties, "lifetime_secs":lifetime,
        })
    }

    fn row(limits: Option<Policy>, expires_at: Timestamp, duties: Option<Vec<Duty>>) -> Assignment {
        Assignment {
            id: "cd".repeat(32),
            revision: NonZeroU64::MIN.saturating_add(8),
            scope: Scope {
                rules: vec!["kept.rule".into()],
                classes: Vec::new(),
                sources: Vec::new(),
            },
            policy: limits,
            processor: None,
            expires_at,
            grant: duties.map(|duties| AssistantDefenseGrant {
                revision: NonZeroU64::MIN,
                duties,
                expires_at,
            }),
        }
    }

    fn visit(row: Assignment) -> (Visit, AssistantDefenseView) {
        let choices = Choices {
            rules: vec!["offered.rule".into()],
            classes: Vec::new(),
            sources: Vec::new(),
            processors: Vec::new(),
        };
        let fresh = AssistantDefenseView {
            assignments: vec![row.clone()],
            choices: choices.clone(),
            human_only: AssistantHumanAction::ALL.to_vec(),
        };
        let visit = Visit {
            grant: NonZeroU64::MIN,
            share: NonZeroU64::MIN,
            writable: true,
            rows: vec![("handle".into(), row)],
            choices,
        };
        (visit, fresh)
    }

    fn planned(
        (visit, fresh): &(Visit, AssistantDefenseView),
        wish: Value,
    ) -> std::result::Result<std::result::Result<Change, Refused>, Box<dyn std::error::Error>> {
        // The host clock is deliberately not on a whole second.
        let checked = Timestamp::from_millisecond(7_000_900)?;
        let wish: Wish = serde_json::from_value(wish)?;
        Ok(visit.change(&wish, fresh, checked))
    }

    #[test]
    fn only_confirming_an_additional_right_needs_the_device() {
        let grant = grant(&["orient"], None);
        let assign = assign(Value::Null, &["offered.rule"], None);
        let revoke = json!({"kind":"revoke", "assignment":"handle"});
        let unassign = json!({"kind":"unassign", "assignment":"handle"});
        for (change, device) in [
            (grant, true),
            (assign, true),
            (revoke, false),
            (unassign, false),
        ] {
            let apply = json!({"op":"apply", "review":"r", "change":change});
            assert_eq!(needs_device(&apply), device, "{apply}");
            assert!(!needs_device(&json!({"op":"preview", "change":change})));
            let mut unknown = apply;
            unknown["extra"] = json!(true);
            assert!(!needs_device(&unknown));
        }
        for other in [json!({"op":"open"}), json!({"op":"apply"}), Value::Null] {
            assert!(!needs_device(&other));
        }
        let work = json!({"kind":"recommend"});
        assert!(needs_device(
            &json!({"op":"start", "review":"r", "finding":"f", "work":work})
        ));
        for other in [
            json!({"op":"findings"}),
            json!({"op":"ask", "finding":"f", "work":work}),
            json!({"op":"state"}),
            json!({"op":"start", "review":"r", "finding":"f", "work":{"kind":"isolate"}}),
        ] {
            assert!(!needs_device(&other), "{other}");
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        for operation in [
            json!({"op":"open", "sharing_revision":1}),
            json!({"op":"preview", "change":{"kind":"revoke", "assignment":"h", "id":"x"}}),
            json!({"op":"preview", "change":{"kind":"enforce", "assignment":"h"}}),
            json!({"op":"preview", "change":{"kind":"grant", "assignment":"h", "duties":["sign"]}}),
            json!({"op":"findings", "finding":"f"}),
            json!({"op":"state", "work":{"kind":"assess"}}),
            json!({"op":"ask", "finding":"f", "work":{"kind":"isolate"}}),
            json!({"op":"ask", "finding":"f", "work":{"kind":"assess", "id":"x"}}),
            json!({"op":"ask", "finding":"f", "work":{"kind":"collect", "evidence":"journal"}}),
            json!({"op":"start", "finding":"f", "work":{"kind":"assess"}}),
        ] {
            assert!(serde_json::from_value::<Operation>(operation).is_err());
        }
        for operation in [
            json!({"op":"open"}),
            json!({"op":"findings"}),
            json!({"op":"state"}),
            json!({"op":"ask", "finding":"f", "work":{"kind":"collect", "evidence":"defense_audit"}}),
        ] {
            assert!(serde_json::from_value::<Operation>(operation).is_ok());
        }
    }

    fn incident(rule: &str, grant: u64) -> AssignedIncident {
        AssignedIncident {
            finding_id: "00000000-0000-4000-8000-000000000001".into(),
            record_digest: "ab".repeat(32),
            rule: rule.into(),
            assistant_instance: "one".into(),
            assistant_name: "Sol".into(),
            source: "source".into(),
            coordinator_epoch: 1,
            sentinel: "00000000-0000-4000-8000-000000000002".into(),
            sequence: 5,
            // The revision of the terms, not the one of the state.
            assignment_revision: 3,
            grant_revision: grant,
            expires_unix: 1_900_000_000,
            advice: harwness_sdk::AssignmentAdvice::MonitorOnly,
            ticket: None,
        }
    }

    fn board(
        view: &AssistantDefenseView,
        row: &AssignedIncident,
    ) -> std::result::Result<Board, Box<dyn std::error::Error>> {
        Ok(Board {
            grant: NonZeroU64::MIN,
            share: NonZeroU64::MIN,
            until: Instant::now() + LEASE,
            findings: vec![Finding::new("finding-handle".into(), view, row)],
            reviewers: Some(vec![Reviewer {
                handle: "reviewer-handle".into(),
                instance: AssistantInstanceId::parse("peer-01").map_err(|_| "peer")?,
                name: "Luna".into(),
            }]),
        })
    }

    #[test]
    fn a_finding_is_bound_by_its_grant_and_shows_no_id() -> TestResult {
        let shown = row(None, Timestamp::MAX, Some(vec![Duty::Recommend]));
        let (_, mut view) = visit(shown.clone());
        let known = board(&view, &incident("kept.rule", 1))?;
        let finding = known.finding("finding-handle").ok_or("finding")?;
        let work = known.work(finding, &Task::Recommend {}).ok_or("work")?;
        assert_eq!(work.expected.get(), 9);
        assert!(known.work(finding, &Task::Analyze {}).is_none());
        let review = |reviewer: &str, max_tokens| Task::SecondReview {
            reviewer: reviewer.into(),
            max_tokens,
            wall_secs: 300,
        };
        assert!(
            known
                .work(finding, &review("reviewer-handle", 16_000))
                .is_some()
        );
        // Neither an id in place of the handle nor a limit beyond the bounds.
        assert!(known.work(finding, &review("peer-01", 16_000)).is_none());
        assert!(
            known
                .work(finding, &review("reviewer-handle", 100_001))
                .is_none()
        );
        let data = known.show(true);
        assert_eq!(
            data["findings"][0]["work"],
            json!(["recommend", "second_review"])
        );
        assert_eq!(
            data["reviewers"],
            json!([{"reviewer":"reviewer-handle", "name":"Luna"}])
        );
        let text = data.to_string();
        for hidden in [
            shown.id.as_str(),
            &work.record_digest,
            &work.finding_id,
            &work.sentinel,
            "peer-01",
            "revision",
        ] {
            assert!(!text.contains(hidden), "{hidden}");
        }

        for other in [incident("kept.rule", 2), incident("other.rule", 1)] {
            assert!(covered(&view, &other).is_none());
        }
        // Two possible assignments are as good as none.
        view.assignments.push(shown);
        let double = board(&view, &incident("kept.rule", 1))?;
        assert_eq!(double.show(true)["findings"][0]["work"], json!([]));
        Ok(())
    }

    #[test]
    fn every_kind_of_work_needs_its_own_duty() {
        for (duties, expected) in [
            (None, Vec::new()),
            (Some(vec![Duty::Notify, Duty::Recover]), Vec::new()),
            (Some(vec![Duty::Analyze]), vec![Offer::Analyze]),
            (
                Some(vec![Duty::Custody]),
                vec![Offer::FindingRecord, Offer::DefenseAudit],
            ),
            // Without a chosen model there is nobody who could assess.
            (Some(vec![Duty::Orient]), vec![Offer::SecondReview]),
        ] {
            assert_eq!(offers(&row(None, Timestamp::MAX, duties)), expected);
        }
        let mut chosen = row(None, Timestamp::MAX, Some(vec![Duty::Orient]));
        chosen.processor = Some(Processor {
            route: "route".into(),
            model: "model".into(),
            destination: "place".into(),
            revision: NonZeroU64::MIN,
        });
        assert_eq!(offers(&chosen), [Offer::Assess, Offer::SecondReview]);
    }

    #[test]
    fn a_start_repeats_the_preview_and_leaving_the_page_forgets_the_work() -> TestResult {
        let (_, view) = visit(row(None, Timestamp::MAX, Some(vec![Duty::Recommend])));
        let known = board(&view, &incident("kept.rule", 1))?;
        let work = known
            .work(&known.findings[0], &Task::Recommend {})
            .ok_or("work")?;
        let review_until = Timestamp::from_second(7_060)?;
        let order = || Order {
            handle: "order-handle".into(),
            digest: blake3::hash(b"order"),
            work: work.clone(),
            review: "cd".repeat(32),
            review_until,
            until: Instant::now() + LEASE,
            grant: NonZeroU64::MIN,
            share: NonZeroU64::MIN,
        };
        let (action, asked) = order().start();
        assert!(
            action
                == Call::Start {
                    work: work.clone(),
                    review: "cd".repeat(32),
                    review_until,
                }
        );
        assert!(asked.work == work);
        let mut state = State {
            board: Some(known),
            order: Some(order()),
            asked: Some(asked),
            ..State::default()
        };
        state.withdraw();
        assert!(state.board.is_none() && state.order.is_none() && state.asked.is_none());
        Ok(())
    }

    #[test]
    fn only_an_unreadable_question_means_an_older_host() -> TestResult {
        let protocol = SdkError::RemoteCall(RemoteCallErrorKind::Protocol);
        let (id, expected) = ("cd".repeat(32), NonZeroU64::MIN);
        let control = HostControl {
            id: id.clone(),
            expected,
            kind: ControlKind::WithdrawChecks {},
        };
        for action in [
            Call::Checks {
                id: id.clone(),
                expected,
            },
            Call::Learning { id, expected },
            Call::Propose {
                control: control.clone(),
            },
        ] {
            let status = unsupported(&protocol, newer(&action));
            assert_eq!(status, Some("control_unsupported"));
        }
        for action in [
            Call::Inspect {},
            Call::Settle {
                control,
                review: "cd".repeat(32),
                review_until: Timestamp::from_second(7_060)?,
            },
        ] {
            assert_eq!(unsupported(&protocol, newer(&action)), None);
        }
        let ask = Some("work_unsupported");
        assert_eq!(unsupported(&protocol, ask), ask);
        for kind in [
            RemoteCallErrorKind::Transport,
            RemoteCallErrorKind::AuthorityRevoked,
            RemoteCallErrorKind::Busy,
        ] {
            assert_eq!(unsupported(&SdkError::RemoteCall(kind), ask), None);
        }
        Ok(())
    }

    #[test]
    fn terms_accept_known_names_and_last_until_revoked_by_default() -> TestResult {
        let visit = visit(row(None, Timestamp::MAX, None));
        assert!(matches!(
            planned(&visit, assign(Value::Null, &["offered.rule"], None))?,
            Ok(Change::Assign { id: None, expected: 0, expires_at, .. })
                if expires_at == Timestamp::MAX
        ));
        assert!(matches!(
            planned(&visit, assign(Value::Null, &["offered.rule"], Some(DAY)))?,
            Ok(Change::Assign { expires_at, .. })
                if expires_at == Timestamp::from_second(7_000 + i64::from(DAY))?
        ));
        assert!(matches!(
            planned(&visit, assign(json!("handle"), &["kept.rule"], None))?,
            Ok(Change::Assign {
                id: Some(_),
                expected: 9,
                ..
            })
        ));
        for refused in [
            assign(Value::Null, &["kept.rule"], None),
            assign(Value::Null, &[], None),
            assign(Value::Null, &["offered.rule"], Some(0)),
            assign(json!("other"), &["offered.rule"], None),
        ] {
            assert!(matches!(planned(&visit, refused)?, Err(Refused::Invalid)));
        }
        let mut processor = assign(Value::Null, &["offered.rule"], None);
        processor["processor"] = json!(0);
        assert!(matches!(planned(&visit, processor)?, Err(Refused::Invalid)));
        Ok(())
    }

    #[test]
    fn duties_follow_the_limits_and_the_end_of_their_assignment() -> TestResult {
        let last = Timestamp::from_second(7_000 + i64::from(DAY))?;
        let older = visit(row(None, last, None));
        for (duties, lifetime) in [(&["learn"][..], None), (&[][..], Some(9 * DAY))] {
            assert!(matches!(
                planned(&older, grant(duties, lifetime))?,
                Ok(Change::Grant { expires_at, expected: 9, .. }) if expires_at == last
            ));
        }
        for duties in [&["notify"][..], &["orient", "orient"]] {
            assert!(matches!(
                planned(&older, grant(duties, None))?,
                Err(Refused::Invalid)
            ));
        }
        let mut limits: Policy = serde_json::from_value(policy())?;
        limits.retain_secs = Some(DAY);
        let retained = visit(row(Some(limits), Timestamp::MAX, None));
        assert!(planned(&retained, grant(&["learn"], None))?.is_err());
        assert!(planned(&retained, grant(&["learn"], Some(DAY)))?.is_ok());
        Ok(())
    }

    #[test]
    fn a_moved_row_is_never_changed_and_only_a_grant_can_be_withdrawn() -> TestResult {
        let revoke = || json!({"kind":"revoke", "assignment":"handle"});
        let unassign = || json!({"kind":"unassign", "assignment":"handle"});
        let bare = visit(row(None, Timestamp::MAX, None));
        assert!(planned(&bare, revoke())?.is_err());
        assert!(planned(&bare, unassign())?.is_ok());
        let mut granted = visit(row(None, Timestamp::MAX, Some(Vec::new())));
        assert!(planned(&granted, revoke())?.is_ok());
        if let Some(row) = granted.1.assignments.first_mut() {
            row.revision = row.revision.saturating_add(1);
        }
        for wish in [revoke(), unassign(), grant(&["orient"], None)] {
            assert!(matches!(planned(&granted, wish)?, Err(Refused::Changed)));
        }
        Ok(())
    }

    #[test]
    fn an_unlimited_end_is_never_a_date_and_no_id_is_shown() {
        let row = row(None, Timestamp::MAX, Some(vec![Duty::Orient]));
        let shown = show_assignment(None, &row);
        assert_eq!(shown["until_revoked"], json!(true));
        assert_eq!(shown["grant"]["until_revoked"], json!(true));
        let text = shown.to_string();
        assert!(!text.contains("9999") && !text.contains(&row.id));
    }

    #[test]
    fn a_missing_function_explains_itself_once() {
        let mut state = State::default();
        state.withdraw();
        assert_eq!(state.refused, Refusal::No);
        state.refused = Refusal::Explained;
        state.withdraw();
        assert_eq!(state.refused, Refusal::Hidden);
        state.withdraw();
        assert_eq!(state.refused, Refusal::Hidden);
        for kind in [
            RemoteCallErrorKind::AuthorityDenied,
            RemoteCallErrorKind::AuthorityRevoked,
        ] {
            let error = SdkError::RemoteCall(kind);
            assert_eq!(missing(&error), Some(Missing::Sharing));
        }
        let error = SdkError::RemoteCall(RemoteCallErrorKind::Transport);
        assert_eq!(missing(&error), None);
    }

    const RECEIPT: &str = "00000000-0000-4000-8000-000000000007";

    fn controls() -> Vec<Value> {
        let field = "working_style";
        vec![
            json!({
                "kind":"allow_checks", "sources":[3], "session":false, "status":true,
                "progress":false, "max_queries":4, "max_secs":45, "budget":4,
                "capture":false, "escalate":true,
            }),
            json!({"kind":"withdraw_checks"}),
            json!({"kind":"enable_field", "field":"review_focus"}),
            json!({"kind":"disable_field", "field":field}),
            json!({"kind":"pin_field", "field":field}),
            json!({"kind":"unpin_field", "field":"limitation"}),
            json!({"kind":"clear_field", "field":field}),
            json!({
                "kind":"observe", "decision":"decision", "field":field, "value":"evidence_first",
            }),
            json!({"kind":"use_decision", "decision":"decision", "usage":"pin"}),
            json!({"kind":"use_decision", "decision":"decision", "usage":"ignore"}),
            json!({"kind":"use_decision", "decision":"decision", "usage":"forget"}),
            json!({"kind":"learn_answer", "answer":"answer"}),
            json!({"kind":"accept_lesson", "suggestion":"suggestion", "wording":"Eigener Text"}),
            json!({"kind":"accept_lesson", "suggestion":"updates", "wording":null}),
            json!({"kind":"decline_lesson", "suggestion":"suggestion"}),
            json!({"kind":"reword_lesson", "lesson":"lesson", "wording":null}),
            json!({"kind":"remove_lesson", "lesson":"lesson"}),
        ]
    }

    fn checks_sheet() -> std::result::Result<Sheet, serde_json::Error> {
        let limits = json!({
            "permission":11, "sources":[1], "session":true, "status":true, "progress":false,
            "max_queries":4, "max_secs":45, "budget":4, "capture":false, "escalate":true,
        });
        serde_json::from_value(json!({
            "state":"allowed", "current":{"limits":limits},
            "permitted":{
                "revision":7_340_021, "sources":[
                    {"position":3, "kind":"android", "display_name":"Phone"},
                ],
                "session":true, "status":true, "progress":false, "capture":false,
            },
            "missing":["permission_changed"],
        }))
        .map(Sheet::Checks)
    }

    fn learning_sheet() -> std::result::Result<Sheet, serde_json::Error> {
        let lesson = |id: &str| {
            json!({
                "id":id.repeat(32), "incident":"ab".repeat(32), "lesson":{"kind":"false_alarm"},
                "sources":[{"origin":"assessment"}], "conflicts":[], "incomplete":false,
                "confidence":"single_incident", "own_text":true,
            })
        };
        let learning = serde_json::from_value(json!({
            "fields":[
                {
                    "field":"working_style", "active":true, "pinned":false,
                    "observations":[{
                        "id":"0a".repeat(32), "value":"summary_first", "receipt":RECEIPT,
                        "decided_unix":7_000,
                    }],
                },
                {
                    "field":"incident_lesson", "active":true, "pinned":false,
                    "lessons":[lesson("0b")],
                },
                {"field":"limitation", "active":true, "pinned":true, "lessons":[]},
            ],
            "decisions":[{
                "receipt":RECEIPT, "answer":"treat_normally", "decided_unix":7_000,
                "usage":"normal", "own_text":false,
            }],
            "answers":[{
                "receipt":"00000000-0000-4000-8000-000000000008", "answer":"allow_current",
                "decided_unix":7_000,
            }],
            "suggestions":[
                {"state":"open", "lesson":lesson("0c")},
                {"state":"updates_accepted", "lesson":lesson("0d")},
            ],
            "omitted":0, "others_hidden":false,
        }))?;
        let handles = Handles {
            decisions: vec!["decision".into()],
            answers: vec!["answer".into()],
            suggestions: vec!["suggestion".into(), "updates".into()],
            lessons: vec![Vec::new(), vec!["lesson".into()], Vec::new()],
        };
        Ok(Sheet::Learning(learning, handles))
    }

    #[test]
    fn controls_are_strict_and_name_no_revision() {
        for control in controls() {
            for operation in [
                json!({"op":"propose", "control":control}),
                json!({"op":"settle", "review":"r", "control":control}),
            ] {
                assert!(serde_json::from_value::<Operation>(operation).is_ok());
            }
            for (name, value) in [("permission", 1), ("expected", 1), ("replaces", 1)] {
                let mut unknown = control.clone();
                unknown[name] = json!(value);
                let operation = json!({"op":"propose", "control":unknown});
                assert!(serde_json::from_value::<Operation>(operation).is_err());
            }
        }
        for operation in [
            json!({"op":"checks"}),
            json!({"op":"checks", "assignment":"h", "expected":1}),
            json!({"op":"learning", "assignment":"h", "id":"x"}),
            json!({"op":"settle", "control":{"kind":"withdraw_checks"}}),
            json!({"op":"propose", "control":{"kind":"isolate"}}),
            json!({"op":"propose", "control":{"kind":"enable_field", "field":"answers"}}),
        ] {
            assert!(serde_json::from_value::<Operation>(operation).is_err());
        }
        for part in ["checks", "learning"] {
            let operation = json!({"op":part, "assignment":"h"});
            assert!(serde_json::from_value::<Operation>(operation).is_ok());
        }
    }

    #[test]
    fn only_a_change_that_takes_back_works_without_the_device() -> TestResult {
        let (checks, learning) = (checks_sheet()?, learning_sheet()?);
        for value in controls() {
            let control: Control = serde_json::from_value(value.clone())?;
            let kind = checks
                .kind(&control)
                .or_else(|| learning.kind(&control))
                .ok_or_else(|| format!("not offered: {value}"))?;
            assert_eq!(control.needs_device(), !kind.shrinks(), "{value}");
            let settle = json!({"op":"settle", "review":"r", "control":value});
            assert_eq!(needs_device(&settle), control.needs_device());
            assert!(!needs_device(&json!({"op":"propose", "control":value})));
            let host = HostControl {
                id: "cd".repeat(32),
                expected: NonZeroU64::MIN,
                kind,
            };
            assert!(host.valid(), "{value}");
            assert!(!control.summary(None).contains("Eigener Text"));
        }
        for part in ["checks", "learning"] {
            assert!(!needs_device(&json!({"op":part, "assignment":"h"})));
        }
        Ok(())
    }

    #[test]
    fn no_id_receipt_or_revision_of_the_host_is_shown() -> TestResult {
        for sheet in [checks_sheet()?, learning_sheet()?] {
            let mut texts = vec![sheet.show().to_string()];
            for value in controls() {
                texts.push(sheet.about(&serde_json::from_value(value)?).to_string());
            }
            for text in texts {
                for hidden in [
                    RECEIPT,
                    "00000000-0000-4000-8000-000000000008",
                    &"ab".repeat(32),
                    &"0a".repeat(32),
                    &"0b".repeat(32),
                    &"0c".repeat(32),
                    &"0d".repeat(32),
                    "7340021",
                    "revision",
                    "receipt",
                    "incident\":",
                ] {
                    assert!(!text.contains(hidden), "{hidden}");
                }
            }
        }
        let shown = checks_sheet()?.show();
        assert_eq!(shown["same_permission"], json!(false));
        assert_eq!(shown["started_24h"], Value::Null);
        // A list the host did not show is not an empty one.
        let shown = learning_sheet()?.show();
        assert_eq!(shown["fields"][0]["lessons"], Value::Null);
        assert_eq!(shown["fields"][2]["lessons"], json!([]));
        assert_eq!(
            shown["fields"][0]["observations"][0]["decision"],
            "decision"
        );
        Ok(())
    }

    #[test]
    fn only_what_the_page_offered_can_be_proposed() -> TestResult {
        let (checks, learning) = (checks_sheet()?, learning_sheet()?);
        let mut refused = vec![
            json!({"kind":"use_decision", "decision":"answer", "usage":"forget"}),
            json!({"kind":"learn_answer", "answer":"decision"}),
            json!({"kind":"decline_lesson", "suggestion":"lesson"}),
            json!({"kind":"decline_lesson", "suggestion":"updates"}),
            json!({"kind":"accept_lesson", "suggestion":"updates", "wording":"Text"}),
            json!({"kind":"remove_lesson", "lesson":"suggestion"}),
            json!({"kind":"remove_lesson", "lesson":"0b".repeat(32)}),
            json!({"kind":"enable_field", "field":"working_style"}),
            json!({"kind":"pin_field", "field":"limitation"}),
            json!({
                "kind":"observe", "decision":"decision", "field":"working_style",
                "value":"summary_first",
            }),
        ];
        for (name, value) in [
            ("sources", json!([1])),
            ("session", json!(true)),
            ("progress", json!(true)),
            ("capture", json!(true)),
        ] {
            let mut wider = controls().remove(0);
            wider[name] = value;
            refused.push(wider);
        }
        for value in refused {
            let control: Control = serde_json::from_value(value.clone())?;
            let found = checks.kind(&control).or_else(|| learning.kind(&control));
            assert!(found.is_none(), "{value}");
        }
        let observe = json!({
            "kind":"observe", "decision":"decision", "field":"working_style",
            "value":"evidence_first",
        });
        let observe: Control = serde_json::from_value(observe)?;
        assert!(matches!(
            learning.kind(&observe),
            Some(ControlKind::Observe { replaces: Some(id), .. }) if id == "0a".repeat(32)
        ));
        // Unknown observations cannot name what would be replaced.
        let Sheet::Learning(mut rows, handles) = learning else {
            return Err("sheet".into());
        };
        rows.fields[0].observations = None;
        assert!(learning_kind(&rows, &handles, &observe).is_none());
        rows.missing = vec![Reason::LearnDuty];
        for value in controls() {
            let control: Control = serde_json::from_value(value)?;
            if let Some(kind) = learning_kind(&rows, &handles, &control) {
                assert!(kind.shrinks());
            }
        }
        Ok(())
    }

    #[test]
    fn a_settle_repeats_the_proposal_and_leaving_the_page_forgets_it() -> TestResult {
        let control = HostControl {
            id: "cd".repeat(32),
            expected: NonZeroU64::MIN.saturating_add(8),
            kind: ControlKind::WithdrawChecks {},
        };
        let review_until = Timestamp::from_second(7_060)?;
        let motion = || Motion {
            handle: "motion-handle".into(),
            digest: blake3::hash(b"motion"),
            control: control.clone(),
            review: "ef".repeat(32),
            review_until,
            until: Instant::now() + LEASE,
            grant: NonZeroU64::MIN,
            share: NonZeroU64::MIN,
            device: false,
        };
        let expected = Call::Settle {
            control: control.clone(),
            review: "ef".repeat(32),
            review_until,
        };
        assert!(motion().settle() == expected);
        assert_eq!(
            settled(&Answer::Status(uncertain())),
            json!({"status":"control_lost"})
        );
        let mut state = State {
            place: Some(Place {
                handle: "handle".into(),
                id: "cd".repeat(32),
            }),
            desk: Some(Desk {
                grant: NonZeroU64::MIN,
                share: NonZeroU64::MIN,
                until: Instant::now() + LEASE,
                revision: NonZeroU64::MIN,
                sheet: checks_sheet()?,
            }),
            motion: Some(motion()),
            ..State::default()
        };
        state.withdraw();
        assert!(state.place.is_none() && state.desk.is_none() && state.motion.is_none());
        Ok(())
    }
}
