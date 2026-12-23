//! Protection state of the server: which security findings the selected
//! assistant accompanies and with which duties. The browser only sees random
//! handles. Assignment ids, the sharing revision and the review token stay in
//! this bridge. A change is previewed against a fresh read and sent once.
//! Work on a current finding goes the same way, and after a lost answer only
//! its state is asked for.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssignedIncident, AssistantDefenseAction as Call, AssistantDefenseAssignment as Assignment,
    AssistantDefenseChange as Change, AssistantDefenseChoices as Choices,
    AssistantDefenseDuty as Duty, AssistantDefenseEvidence as Evidence,
    AssistantDefensePolicy as Policy, AssistantDefenseProcessor as Processor,
    AssistantDefenseReply as Reply, AssistantDefenseResult as Outcome,
    AssistantDefenseScope as Scope, AssistantDefenseView, AssistantDefenseWork,
    AssistantDefenseWorkKind as Kind, AssistantInstanceId, DodError, RemoteCallErrorKind,
    RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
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
        Ok(
            Operation::Open {}
            | Operation::Preview { .. }
            | Operation::Findings {}
            | Operation::Ask { .. }
            | Operation::State {},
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

/// An older host cannot read `Ask` and answers with a plain protocol error. The
/// same error on any other call says nothing of that kind.
fn unsupported(error: &SdkError, asking: bool) -> bool {
    asking && matches!(error, SdkError::RemoteCall(RemoteCallErrorKind::Protocol))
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
    let asking = matches!(action, Call::Ask { .. });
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
        Err(error) if unsupported(&error, asking) => {
            return Ok(Answer::Status(json!({"status":"work_unsupported"})));
        }
        Err(error) => return refused(session, error).await.map(Answer::Status),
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
        // Answers to requests that this page never sends.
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
    fn only_an_unreadable_question_means_an_older_host() {
        let protocol = SdkError::RemoteCall(RemoteCallErrorKind::Protocol);
        assert!(unsupported(&protocol, true));
        assert!(!unsupported(&protocol, false));
        for kind in [
            RemoteCallErrorKind::Transport,
            RemoteCallErrorKind::AuthorityRevoked,
            RemoteCallErrorKind::Busy,
        ] {
            assert!(!unsupported(&SdkError::RemoteCall(kind), true));
        }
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
}
