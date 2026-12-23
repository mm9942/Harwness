//! Protection state of the server. The draft is plain local data. Terms and
//! duties are two changes, and only a fresh read followed by a host preview
//! makes one of them confirmable. Work on a finding is asked for the same way:
//! a fresh list, a host preview and one start. After a lost answer only the
//! state is asked for. Nothing is sent twice.

use std::{num::NonZeroU64, time::Instant};

use harw_tui::hosted::personal::slots::{
    Domain,
    defense::{Action, Step, Work, duty, human, severity, title, work, work_effect, work_state},
};
use harw_types::ImpactSeverity as Severity;
use harwness_sdk::{
    ASSISTANT_DEFENSE_ASSIGNMENTS, AssignedIncident, AssistantDefenseAction as Call,
    AssistantDefenseAssignment as Assignment, AssistantDefenseChange as Change,
    AssistantDefenseContact, AssistantDefenseDuty as Duty, AssistantDefenseEvidence as Evidence,
    AssistantDefensePolicy as Policy, AssistantDefenseProcessor as Processor,
    AssistantDefenseReply as Reply, AssistantDefenseRequest, AssistantDefenseResult as Outcome,
    AssistantDefenseScope as Scope, AssistantDefenseView, AssistantDefenseWork,
    AssistantDefenseWorkKind as Kind, AssistantDefenseWorkState as Progress, AssistantInstanceId,
    AssistantQuietHours, RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage,
    RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, assigned::current, digest,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};

const HOUR: u32 = 3_600;
const DAY: u32 = 24 * HOUR;
const CADENCES: [u32; 4] = [900, HOUR, 6 * HOUR, DAY];
const RUNS: [u16; 3] = [24, 72, 288];
const TOKENS: [u32; 3] = [0, 20_000, 100_000];
const PARALLEL: [u8; 4] = [1, 2, 3, 4];
const SEVERITIES: [Severity; 5] = [
    Severity::Info,
    Severity::Low,
    Severity::Medium,
    Severity::High,
    Severity::Critical,
];
/// Minutes after local midnight.
const QUIET: [Option<(u16, u16)>; 3] = [None, Some((22 * 60, 7 * 60)), Some((23 * 60, 6 * 60))];
/// None is the retention of the host, or an end by revocation only.
const SPANS: [Option<u32>; 4] = [None, Some(7 * DAY), Some(30 * DAY), Some(90 * DAY)];
/// Limits of one second review.
const REVIEW_TOKENS: [u32; 3] = [16_000, 32_000, 100_000];
const REVIEW_SECS: [u32; 3] = [300, 900, HOUR];
const DUTIES: [Duty; 10] = [
    Duty::Orient,
    Duty::Recommend,
    Duty::Analyze,
    Duty::Recover,
    Duty::Learn,
    Duty::Notify,
    Duty::Correlate,
    Duty::Diagnose,
    Duty::ChatEvidence,
    Duty::Custody,
];

/// The menu entry is only a candidate. The host decides about the release.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate() && !chat.defense.refused,
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.defense_step(action))
}

/// Belongs to one selection and ends with it.
#[derive(Default)]
pub(in super::super) struct State {
    /// The host has refused the function for this selection.
    refused: bool,
    page: Option<Page>,
    /// The findings with the work on them. Only one of the two is on display.
    board: Option<Board>,
    /// Separates two pages with otherwise equal content.
    rendered: u64,
}

/// The page on display. Any other page cannot continue.
struct Page {
    token: String,
    grant: NonZeroU64,
    share: NonZeroU64,
    checked: Timestamp,
    writable: bool,
    view: AssistantDefenseView,
    draft: Option<Draft>,
    pending: Option<Pending>,
}

/// One host preview. It is sent at most once.
struct Pending {
    change: Change,
    review: String,
    review_until: Timestamp,
    until: Instant,
}

#[derive(Clone)]
enum Draft {
    Terms(Terms),
    Duties {
        row: usize,
        duties: Vec<Duty>,
        lifetime: Option<u32>,
    },
    Withdraw(usize),
    End(usize),
}

#[derive(Clone)]
struct Terms {
    row: Option<usize>,
    scope: Scope,
    policy: Policy,
    processor: Option<Processor>,
    lifetime: Option<u32>,
}

/// Like [`Page`], for the current findings instead of the assignments.
struct Board {
    token: String,
    grant: NonZeroU64,
    share: NonZeroU64,
    checked: Timestamp,
    /// End of the reads behind the page. A sent order has none, because its
    /// state may be asked for later.
    until: Option<Instant>,
    findings: Vec<Finding>,
    stage: Stage,
}

/// One live finding of the selected assistant.
struct Finding {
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
    index: usize,
    id: String,
    /// Revision of the state. The finding itself only names that of the terms.
    revision: NonZeroU64,
    processor: Option<Processor>,
    offers: Vec<Work>,
}

enum Stage {
    List,
    Kinds(usize),
    Form(usize, Form),
    Review(usize, Order),
    Sent(usize, Sent),
}

/// Limits of a second review.
struct Form {
    peers: Vec<(AssistantInstanceId, String)>,
    reviewer: Option<usize>,
    max_tokens: u32,
    wall_secs: u32,
}

/// One host preview of work. It is sent at most once and with these values.
struct Order {
    work: AssistantDefenseWork,
    kind: Work,
    /// Name and limits of a second review, as shown.
    limits: Vec<String>,
    review: String,
    review_until: Timestamp,
    until: Instant,
}

/// What was asked for last. It is kept only to ask for its state.
struct Sent {
    work: AssistantDefenseWork,
    kind: Work,
    answer: Heard,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Heard {
    State(Progress),
    /// The order may have been stored.
    Lost,
    /// The host knows no open order for this work.
    NotOpen,
}

enum Refusal {
    /// The function is not installed for this device.
    NotOffered,
    /// The owner has not released it for this device.
    NotShared,
    /// An older host does not know requested work. The rest still works.
    NoWork,
}

enum Answer {
    Reply(Box<Reply>, Instant),
    Refused(Refusal),
    /// Only for a start that was already on its way.
    Lost,
}

/// Only the refusal of the session itself means a missing function. A refused
/// call on an open session means a missing release.
fn refusal(error: &SdkError) -> Option<Refusal> {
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
            Some(Refusal::NotOffered)
        }
        SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityRevoked | RemoteCallErrorKind::AuthorityDenied,
        ) => Some(Refusal::NotShared),
        _ => None,
    }
}

/// An older host cannot read `Ask` and answers with a plain protocol error. The
/// same error on any other call says nothing of that kind.
fn unsupported(error: &SdkError, action: &Call) -> bool {
    matches!(action, Call::Ask { .. })
        && matches!(error, SdkError::RemoteCall(RemoteCallErrorKind::Protocol))
}

/// Work that the effective duties of one assignment allow. The host decides
/// again for the exact finding.
fn offers(assignment: &Assignment) -> Vec<Work> {
    let Some(grant) = &assignment.grant else {
        return Vec::new();
    };
    let has = |duty| grant.duties.contains(&duty);
    [
        (
            Work::Assess,
            has(Duty::Orient) && assignment.processor.is_some(),
        ),
        (Work::Recommend, has(Duty::Recommend)),
        (Work::Analyze, has(Duty::Analyze)),
        (Work::FindingRecord, has(Duty::Custody)),
        (Work::DefenseAudit, has(Duty::Custody)),
        (
            Work::SecondReview,
            has(Duty::Orient) || has(Duty::Recommend),
        ),
    ]
    .into_iter()
    .filter_map(|(work, allowed)| allowed.then_some(work))
    .collect()
}

/// Binds two reads by the revision of the grant and the covered rule. The
/// revision in a finding is that of the terms and not the one to expect.
fn findings(view: &AssistantDefenseView, rows: &[&AssignedIncident]) -> Vec<Finding> {
    let covers = |assignment: &Assignment, row: &AssignedIncident| {
        assignment
            .grant
            .as_ref()
            .is_some_and(|grant| grant.revision.get() == row.grant_revision)
            && harw_ops::dod_assignment::covered_rules(
                &assignment.scope.rules,
                &assignment.scope.classes,
            )
            .is_some_and(|rules| rules.contains(&row.rule))
    };
    rows.iter()
        .map(|row| {
            let mut hits = view
                .assignments
                .iter()
                .enumerate()
                .filter(|(_, assignment)| covers(assignment, row));
            let terms = match (hits.next(), hits.next()) {
                (Some((index, assignment)), None) => Some(Covered {
                    index,
                    id: assignment.id.clone(),
                    revision: assignment.revision,
                    processor: assignment.processor.clone(),
                    offers: offers(assignment),
                }),
                _ => None,
            };
            Finding {
                rule: row.rule.clone(),
                terms,
                finding_id: row.finding_id.clone(),
                sentinel: row.sentinel.clone(),
                sequence: row.sequence,
                record_digest: row.record_digest.clone(),
            }
        })
        .collect()
}

impl Finding {
    fn offers(&self) -> &[Work] {
        self.terms
            .as_ref()
            .map_or(&[], |terms| terms.offers.as_slice())
    }

    /// None if the page did not offer this work or the form is not complete.
    fn order(&self, work: Work, form: Option<&Form>) -> Option<AssistantDefenseWork> {
        let terms = self
            .terms
            .as_ref()
            .filter(|terms| terms.offers.contains(&work))?;
        let kind = match work {
            Work::Assess => Kind::Assess {},
            Work::Recommend => Kind::Recommend {},
            Work::Analyze => Kind::Analyze {},
            Work::FindingRecord => Kind::Collect {
                evidence: Evidence::FindingRecord,
            },
            Work::DefenseAudit => Kind::Collect {
                evidence: Evidence::DefenseAudit,
            },
            Work::SecondReview => {
                let form = form?;
                let (reviewer, _) = form.peers.get(form.reviewer?)?;
                Kind::SecondReview {
                    reviewer: reviewer.clone(),
                    max_tokens: form.max_tokens,
                    wall_secs: form.wall_secs,
                }
            }
        };
        Some(AssistantDefenseWork {
            id: terms.id.clone(),
            expected: terms.revision,
            finding_id: self.finding_id.clone(),
            sentinel: self.sentinel.clone(),
            sequence: self.sequence,
            record_digest: self.record_digest.clone(),
            kind,
        })
    }
}

impl Form {
    fn new(peers: Vec<(AssistantInstanceId, String)>) -> Self {
        Self {
            peers,
            reviewer: None,
            max_tokens: REVIEW_TOKENS[0],
            wall_secs: REVIEW_SECS[0],
        }
    }

    /// Applies one local step. False if the form did not offer it.
    fn step(&mut self, step: &Step) -> bool {
        match step {
            Step::Reviewer(at) if *at < self.peers.len() => self.reviewer = Some(*at),
            Step::ReviewTokens => self.max_tokens = next(self.max_tokens, &REVIEW_TOKENS),
            Step::ReviewTime => self.wall_secs = next(self.wall_secs, &REVIEW_SECS),
            _ => return false,
        }
        true
    }
}

impl Order {
    /// Exactly the previewed values, together with the order kept for its state.
    fn start(self) -> (Call, Sent, Instant) {
        let sent = Sent {
            work: self.work.clone(),
            kind: self.kind,
            answer: Heard::Lost,
        };
        let action = Call::Start {
            work: self.work,
            review: self.review,
            review_until: self.review_until,
        };
        (action, sent, self.until)
    }
}

impl Sent {
    /// Only an order that may still move is worth another question.
    fn open(&self) -> bool {
        match self.answer {
            Heard::Lost | Heard::State(Progress::Queued | Progress::Running) => true,
            Heard::NotOpen
            | Heard::State(
                Progress::Done | Progress::NotStarted | Progress::Refused | Progress::Unknown,
            ) => false,
        }
    }
}

/// The next offered value. A stored value outside of them moves to the first.
fn next<T: Copy + PartialEq>(value: T, offered: &[T]) -> T {
    offered
        .iter()
        .position(|item| *item == value)
        .and_then(|at| offered.get(at + 1))
        .or_else(|| offered.first())
        .copied()
        .unwrap_or(value)
}

fn toggle<T: PartialEq>(rows: &mut Vec<T>, item: T) {
    if let Some(at) = rows.iter().position(|row| *row == item) {
        rows.remove(at);
    } else {
        rows.push(item);
    }
}

fn needs_limits(duty: Duty) -> bool {
    match duty {
        Duty::Notify | Duty::Correlate | Duty::Diagnose | Duty::ChatEvidence | Duty::Custody => {
            true
        }
        Duty::Orient | Duty::Recommend | Duty::Analyze | Duty::Recover | Duty::Learn => false,
    }
}

fn defaults() -> Policy {
    Policy {
        cadence_secs: HOUR,
        max_runs: 24,
        max_tokens: 0,
        concurrency: 1,
        contact: AssistantDefenseContact {
            quiet: None,
            min_interval_secs: HOUR,
            severity_floor: Severity::Medium,
        },
        retain_secs: None,
    }
}

/// Offered names, followed by those only the replaced assignment has.
fn names(offered: &[String], kept: Option<&[String]>) -> Vec<String> {
    let mut names = offered.to_vec();
    for name in kept.unwrap_or_default() {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

/// Whole seconds after the host's own check.
fn end(checked: Timestamp, lifetime: u32) -> Option<Timestamp> {
    Timestamp::from_second(checked.as_second().checked_add(i64::from(lifetime))?).ok()
}

/// The longest allowed duration if learning was chosen under a retention
/// period.
fn retained(assignment: &Assignment, duties: &[Duty]) -> Option<u32> {
    assignment
        .policy
        .as_ref()
        .filter(|_| duties.contains(&Duty::Learn))
        .and_then(|policy| policy.retain_secs)
}

impl Terms {
    fn new(row: Option<(usize, &Assignment)>) -> Self {
        let Some((index, assignment)) = row else {
            return Self {
                row: None,
                scope: Scope {
                    rules: Vec::new(),
                    classes: Vec::new(),
                    sources: Vec::new(),
                },
                policy: defaults(),
                processor: None,
                lifetime: None,
            };
        };
        Self {
            row: Some(index),
            scope: assignment.scope.clone(),
            policy: assignment.policy.clone().unwrap_or_else(defaults),
            processor: assignment.processor.clone(),
            lifetime: None,
        }
    }

    fn step(
        &mut self,
        step: &Step,
        rows: &[Vec<String>; 3],
        processors: &[Processor],
        zone: Option<&str>,
    ) -> bool {
        let [rules, classes, sources] = rows;
        let policy = &mut self.policy;
        match step {
            Step::Rule(at) => return pick(&mut self.scope.rules, rules, *at),
            Step::Class(at) => return pick(&mut self.scope.classes, classes, *at),
            Step::Source(at) => return pick(&mut self.scope.sources, sources, *at),
            Step::Cadence => policy.cadence_secs = next(policy.cadence_secs, &CADENCES),
            Step::Runs => policy.max_runs = next(policy.max_runs, &RUNS),
            Step::Tokens => {
                policy.max_tokens = next(policy.max_tokens, &TOKENS);
                if policy.max_tokens == 0 {
                    self.processor = None;
                }
            }
            Step::Parallel => policy.concurrency = next(policy.concurrency, &PARALLEL),
            Step::Interval => {
                policy.contact.min_interval_secs =
                    next(policy.contact.min_interval_secs, &CADENCES);
            }
            Step::Severity => {
                policy.contact.severity_floor = next(policy.contact.severity_floor, &SEVERITIES);
            }
            Step::Quiet => {
                let stored = policy
                    .contact
                    .quiet
                    .as_ref()
                    .map(|quiet| (quiet.from_minute, quiet.until_minute));
                // Without a known zone only the end of the quiet hours is left.
                policy.contact.quiet = zone.and_then(|zone| {
                    next(stored, &QUIET).map(|(from_minute, until_minute)| AssistantQuietHours {
                        time_zone: zone.to_owned(),
                        from_minute,
                        until_minute,
                    })
                });
            }
            Step::Retention => policy.retain_secs = next(policy.retain_secs, &SPANS),
            Step::Processor => {
                let mut offered = vec![None];
                if policy.max_tokens > 0 {
                    offered.extend((0..processors.len()).map(Some));
                }
                let stored = self
                    .processor
                    .as_ref()
                    .and_then(|stored| processors.iter().position(|item| item == stored));
                self.processor = next(stored, &offered).and_then(|at| processors.get(at).cloned());
            }
            Step::Lifetime => self.lifetime = next(self.lifetime, &SPANS),
            _ => return false,
        }
        true
    }
}

fn pick(chosen: &mut Vec<String>, offered: &[String], at: usize) -> bool {
    let Some(name) = offered.get(at) else {
        return false;
    };
    toggle(chosen, name.clone());
    true
}

impl Page {
    fn row(&self, index: usize) -> Option<&Assignment> {
        self.view.assignments.get(index)
    }

    fn names(&self, row: Option<usize>) -> [Vec<String>; 3] {
        let old = row.and_then(|row| self.row(row)).map(|row| &row.scope);
        let choices = &self.view.choices;
        [
            names(&choices.rules, old.map(|old| old.rules.as_slice())),
            names(&choices.classes, old.map(|old| old.classes.as_slice())),
            names(&choices.sources, old.map(|old| old.sources.as_slice())),
        ]
    }

    fn may_create(&self) -> bool {
        let choices = &self.view.choices;
        self.writable
            && self.view.assignments.len() < ASSISTANT_DEFENSE_ASSIGNMENTS
            && !(choices.rules.is_empty() && choices.classes.is_empty())
    }

    /// Applies one local step. False if the page did not offer it.
    fn step(&mut self, step: &Step, zone: Option<&str>) -> bool {
        if !self.writable {
            return false;
        }
        match step {
            Step::New if self.may_create() => {
                self.draft = Some(Draft::Terms(Terms::new(None)));
                return true;
            }
            Step::Terms(at) => {
                let Some(row) = self.row(*at) else {
                    return false;
                };
                self.draft = Some(Draft::Terms(Terms::new(Some((*at, row)))));
                return true;
            }
            Step::Duties(at) => {
                let Some(row) = self.row(*at) else {
                    return false;
                };
                let duties = row
                    .grant
                    .as_ref()
                    .map_or_else(Vec::new, |grant| grant.duties.clone());
                self.draft = Some(Draft::Duties {
                    row: *at,
                    duties,
                    lifetime: None,
                });
                return true;
            }
            _ => {}
        }
        let Some(mut draft) = self.draft.take() else {
            return false;
        };
        let done = match (&mut draft, step) {
            (Draft::Terms(terms), step) => {
                let rows = self.names(terms.row);
                terms.step(step, &rows, &self.view.choices.processors, zone)
            }
            (Draft::Duties { row, duties, .. }, Step::Duty(duty)) => {
                let allowed = self
                    .row(*row)
                    .is_some_and(|row| row.policy.is_some() || !needs_limits(*duty));
                if allowed {
                    toggle(duties, *duty);
                }
                allowed
            }
            (
                Draft::Duties {
                    row,
                    duties,
                    lifetime,
                },
                Step::Lifetime,
            ) => {
                let mut offered = SPANS.to_vec();
                if let Some(keep) = self.row(*row).and_then(|row| retained(row, duties))
                    && !offered.contains(&Some(keep))
                {
                    offered.push(Some(keep));
                }
                *lifetime = next(*lifetime, &offered);
                true
            }
            _ => false,
        };
        self.draft = Some(draft);
        done
    }

    /// The change against a fresh read. None if the rows or names moved.
    fn change(
        &self,
        draft: &Draft,
        fresh: &AssistantDefenseView,
        checked: Timestamp,
    ) -> Option<Change> {
        let current = |index: usize| {
            let old = self.row(index)?;
            fresh
                .assignments
                .iter()
                .find(|row| row.id == old.id && row.revision == old.revision)
        };
        match draft {
            Draft::Terms(terms) => {
                let row = match terms.row {
                    Some(index) => Some(current(index)?),
                    None => None,
                };
                let old = row.map(|row| &row.scope);
                let choices = &fresh.choices;
                let known = |rows: &[String], offered: &[String], kept: Option<&[String]>| {
                    rows.iter().all(|row| {
                        offered.contains(row) || kept.is_some_and(|kept| kept.contains(row))
                    })
                };
                let scope = &terms.scope;
                let processor = terms.processor.as_ref();
                let allowed = scope.valid()
                    && terms.policy.valid()
                    && terms.policy.retain_secs != Some(0)
                    && known(
                        &scope.rules,
                        &choices.rules,
                        old.map(|old| old.rules.as_slice()),
                    )
                    && known(
                        &scope.classes,
                        &choices.classes,
                        old.map(|old| old.classes.as_slice()),
                    )
                    && known(
                        &scope.sources,
                        &choices.sources,
                        old.map(|old| old.sources.as_slice()),
                    )
                    && processor.is_none_or(|processor| {
                        terms.policy.max_tokens > 0 && choices.processors.contains(processor)
                    });
                if !allowed {
                    return None;
                }
                Some(Change::Assign {
                    id: row.map(|row| row.id.clone()),
                    expected: row.map_or(0, |row| row.revision.get()),
                    scope: scope.clone(),
                    policy: terms.policy.clone(),
                    processor: processor.cloned(),
                    expires_at: match terms.lifetime {
                        Some(lifetime) => end(checked, lifetime)?,
                        None => Timestamp::MAX,
                    },
                })
            }
            Draft::Duties {
                row,
                duties,
                lifetime,
            } => {
                let row = current(*row)?;
                // A right never outlives its assignment.
                let expires_at = match lifetime {
                    Some(lifetime) => end(checked, *lifetime)?.min(row.expires_at),
                    None => row.expires_at,
                };
                if row.policy.is_none() && duties.iter().any(|duty| needs_limits(*duty)) {
                    return None;
                }
                if let Some(keep) = retained(row, duties)
                    && expires_at > end(checked, keep)?
                {
                    return None;
                }
                Some(Change::Grant {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                    duties: duties.clone(),
                    expires_at,
                })
            }
            Draft::Withdraw(index) => {
                let row = current(*index)?;
                row.grant.as_ref()?;
                Some(Change::Revoke {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                })
            }
            Draft::End(index) => {
                let row = current(*index)?;
                Some(Change::Unassign {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                })
            }
        }
    }
}

fn clock(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn offer(report: &mut Report, token: &str, label: String, step: Step) {
    report.view.options.push(OptionRow {
        label,
        command: Command::Domain(Domain::Defense(Action::Step {
            review: token.to_owned(),
            step,
        })),
        confirmation: None,
    });
}

fn check(chosen: bool, label: &str) -> String {
    format!("[{}] {label}", if chosen { 'x' } else { ' ' })
}

impl Chat {
    /// Also reachable from the read-only list of this assistant's findings.
    pub(in super::super) fn defense_row(&self) -> Option<OptionRow> {
        self.offers(&SLOT).then(|| OptionRow {
            label: title(self.language).to_owned(),
            command: Command::Domain(Domain::Defense(Action::Open)),
            confirmation: None,
        })
    }

    /// The way to the findings from the list of assigned incidents.
    pub(in super::super) fn defense_findings_row(&self) -> Option<OptionRow> {
        self.offers(&SLOT).then(|| {
            self.defense_findings_option("uia_defense.work_open", "Ask for work on a finding")
        })
    }

    fn defense_findings_option(&self, key: &str, english: &'static str) -> OptionRow {
        OptionRow {
            label: self.label(key, english).into(),
            command: Command::Domain(Domain::Defense(Action::Findings)),
            confirmation: None,
        }
    }

    async fn defense_step(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        let page = self.defense.page.take();
        let board = self.defense.board.take();
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let (review, step) = match action {
            Action::Open => return self.defense_open().await,
            Action::Findings => return self.defense_findings().await,
            Action::Step { review, step } => (review, step),
        };
        if let Some(board) = board.filter(|board| board.token == review && board.grant == grant) {
            return self.defense_board_step(board, step).await;
        }
        let mut page = page
            .filter(|page| page.token == review && page.grant == grant)
            .ok_or(CHANGED)?;
        let draft = match step {
            Step::Confirm => {
                let pending = page.pending.take().ok_or(CHANGED)?;
                return self.defense_apply(&page, pending).await;
            }
            Step::Check => page.draft.take().ok_or(CHANGED)?,
            Step::Withdraw(at) => Draft::Withdraw(at),
            Step::End(at) => Draft::End(at),
            step => {
                let zone = jiff::tz::TimeZone::system();
                if !page.step(&step, zone.iana_name()) {
                    return Err(CHANGED.into());
                }
                return self.defense_page(page);
            }
        };
        if !page.writable {
            return Err(CHANGED.into());
        }
        self.defense_check(page, draft).await
    }

    /// One exchange. After a sent confirmation every failure is unconfirmed.
    /// For a start that is an answer of its own, so that the order is kept.
    async fn defense_call(
        &self,
        share: Option<NonZeroU64>,
        action: Call,
        until: Option<Instant>,
    ) -> Result<Answer, String> {
        let selected = self.selected()?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let request = AssistantDefenseRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            sharing_revision: share,
            action,
        };
        request.validate().map_err(|_| CHANGED)?;
        let writes = request.action.writes();
        let starts = matches!(request.action, Call::Start { .. });
        let failure = if writes {
            self.label(
                "personal.review_lost",
                "Change unconfirmed. Reopen the current status before any retry.",
            )
        } else {
            UNAVAILABLE
        };
        self.verify().await?;
        let start = Instant::now();
        let lease = self.valid_until.ok_or(CHANGED)?;
        let deadline = until.map_or(lease, |until| until.min(lease));
        if start >= deadline {
            return Err(CHANGED.into());
        }
        let call = self.client.defense_if_current(
            &self.selection,
            grant,
            share,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) if !writes => {
                let refused = if unsupported(&error, &request.action) {
                    Refusal::NoWork
                } else {
                    refusal(&error).ok_or(failure)?
                };
                self.verify().await?;
                return Ok(Answer::Refused(refused));
            }
            _ if starts => return Ok(Answer::Lost),
            _ => return Err(failure.into()),
        };
        match self.defense_checked(&request, &reply, start).await {
            Ok(()) => Ok(Answer::Reply(Box::new(reply), start)),
            Err(_) if starts => Ok(Answer::Lost),
            Err(_) => Err(failure.into()),
        }
    }

    async fn defense_checked(
        &self,
        request: &AssistantDefenseRequest,
        reply: &Reply,
        start: Instant,
    ) -> Result<(), String> {
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        reply.validate_for(request).map_err(|_| CHANGED)?;
        projection_deadline(start, reply.checked_at, reply.expires_at)?;
        Ok(())
    }

    async fn defense_open(&mut self) -> Result<Report, String> {
        let reply = match self.defense_call(None, Call::Inspect {}, None).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Refused(refusal) => return self.defense_refused(&refusal),
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let Outcome::View { view } = reply.result else {
            return Err(UNAVAILABLE.into());
        };
        self.defense_page(Page {
            token: String::new(),
            grant: reply.grant_revision,
            share: reply.sharing_revision,
            checked: reply.checked_at,
            writable: reply.writable,
            view: *view,
            draft: None,
            pending: None,
        })
    }

    /// Reads again and previews only against the unchanged state.
    async fn defense_check(&mut self, page: Page, draft: Draft) -> Result<Report, String> {
        let fresh = match self.defense_call(None, Call::Inspect {}, None).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Refused(refusal) => return self.defense_refused(&refusal),
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let Outcome::View { view } = fresh.result else {
            return Err(UNAVAILABLE.into());
        };
        let change = (fresh.sharing_revision == page.share && fresh.writable)
            .then(|| page.change(&draft, &view, fresh.checked_at))
            .flatten();
        let Some(change) = change else {
            return self.defense_notice("changed", self.defense_changed().into());
        };
        let action = Call::Preview {
            change: change.clone(),
        };
        let (reply, start) = match self
            .defense_call(Some(fresh.sharing_revision), action, None)
            .await?
        {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Refused(refusal) => return self.defense_refused(&refusal),
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let (review, review_until) = match reply.result {
            Outcome::Review {
                review,
                review_until,
            } => (review, review_until),
            result => return self.defense_outcome(result),
        };
        let until =
            projection_deadline(start, reply.checked_at, reply.expires_at.min(review_until))?;
        // Only a review shortens the page. A form keeps the permission time.
        let until = self.valid_until.map_or(until, |lease| lease.min(until));
        self.valid_until = Some(until);
        self.defense_page(Page {
            token: String::new(),
            grant: reply.grant_revision,
            share: reply.sharing_revision,
            checked: reply.checked_at,
            writable: reply.writable,
            view: *view,
            draft: None,
            pending: Some(Pending {
                change,
                review,
                review_until,
                until,
            }),
        })
    }

    async fn defense_apply(&mut self, page: &Page, pending: Pending) -> Result<Report, String> {
        let action = Call::Apply {
            change: pending.change,
            review: pending.review,
            review_until: pending.review_until,
        };
        match self
            .defense_call(Some(page.share), action, Some(pending.until))
            .await?
        {
            Answer::Reply(reply, _) => self.defense_outcome(reply.result),
            Answer::Refused(_) | Answer::Lost => Err(UNAVAILABLE.into()),
        }
    }

    /// Reads the assignments and the live findings again. A failed read of the
    /// findings is unknown and neither an error nor an empty list.
    async fn defense_findings(&mut self) -> Result<Report, String> {
        let (reply, start) = match self.defense_call(None, Call::Inspect {}, None).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Refused(refusal) => return self.defense_refused(&refusal),
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        let Outcome::View { view } = reply.result else {
            return Err(UNAVAILABLE.into());
        };
        if !reply.writable {
            return self.defense_notice("read_only", self.defense_read_only()?);
        }
        let Some((findings, ends)) = self.defense_rows(&view).await? else {
            return self.defense_notice(
                "findings_unavailable",
                self.label(
                    "uia_defense.work_findings_unavailable",
                    "The findings are unknown right now. The server did not release or confirm them. Nothing was sent.",
                )
                .into(),
            );
        };
        let until = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        self.defense_board(Board {
            token: String::new(),
            grant: reply.grant_revision,
            share: reply.sharing_revision,
            checked: reply.checked_at,
            until: Some(ends.map_or(until, |ends| ends.min(until))),
            findings,
            stage: Stage::List,
        })
    }

    /// The current findings of this assistant and when the first of them ends.
    /// None if the host did not release or confirm them.
    async fn defense_rows(
        &self,
        view: &AssistantDefenseView,
    ) -> Result<Option<(Vec<Finding>, Option<Instant>)>, String> {
        let target = self.selected()?;
        self.verify().await?;
        // Dropping the reader would retire the rows before they are matched.
        let Ok(reader) = self.client.open_dod_reader() else {
            return Ok(None);
        };
        let start = Instant::now();
        let read = reader.read_assignments().await;
        self.verify().await?;
        let Ok(snapshot) = read else {
            return Ok(None);
        };
        let Ok(rows) = current(target, &snapshot) else {
            return Ok(None);
        };
        let checked = Timestamp::from_second(snapshot.as_of_unix).map_err(|_| CHANGED)?;
        let mut ends: Option<Instant> = None;
        for row in &rows {
            let expiry = Timestamp::from_second(row.expires_unix).map_err(|_| CHANGED)?;
            let Ok(end) = projection_deadline(start, checked, expiry) else {
                return Ok(None);
            };
            ends = Some(ends.map_or(end, |ends| ends.min(end)));
        }
        Ok(Some((findings(view, &rows), ends)))
    }

    async fn defense_board_step(&mut self, mut board: Board, step: Step) -> Result<Report, String> {
        if board.until.is_some_and(|until| Instant::now() >= until) {
            return Err(CHANGED.into());
        }
        let stage = std::mem::replace(&mut board.stage, Stage::List);
        match (stage, step) {
            (Stage::List, Step::Finding(at))
                if board
                    .findings
                    .get(at)
                    .is_some_and(|finding| !finding.offers().is_empty()) =>
            {
                board.stage = Stage::Kinds(at);
                self.defense_board(board)
            }
            (Stage::Kinds(at), Step::Ask(Work::SecondReview)) => {
                let own = &self.selected()?.instance.key;
                let peers: Vec<_> = self
                    .directory()
                    .await?
                    .into_iter()
                    .filter(|row| {
                        let key = &row.instance.key;
                        key.instance_id != own.instance_id && key.scope == own.scope
                    })
                    .map(|row| (row.instance.key.instance_id, row.display_name))
                    .collect();
                if peers.is_empty() {
                    let mut report =
                        self.report(title(self.language), json!({ "status": "no_reviewer" }))?;
                    report.view.rows.push(
                        self.label(
                            "uia_defense.work_no_peer",
                            "No other assistant of yours is visible for a second review.",
                        )
                        .into(),
                    );
                    report.view.options.push(self.defense_back());
                    return Ok(report);
                }
                board.stage = Stage::Form(at, Form::new(peers));
                self.defense_board(board)
            }
            (Stage::Kinds(at), Step::Ask(kind)) => self.defense_ask(board, at, kind, None).await,
            (Stage::Form(at, form), Step::Check) => {
                self.defense_ask(board, at, Work::SecondReview, Some(&form))
                    .await
            }
            (Stage::Form(at, mut form), step) => {
                if !form.step(&step) {
                    return Err(CHANGED.into());
                }
                board.stage = Stage::Form(at, form);
                self.defense_board(board)
            }
            (Stage::Review(at, order), Step::Confirm) => self.defense_start(board, at, order).await,
            (Stage::Sent(at, sent), Step::State) if sent.open() => {
                self.defense_state(board, at, sent).await
            }
            _ => Err(CHANGED.into()),
        }
    }

    /// The host preview of exactly one kind of work on one finding.
    async fn defense_ask(
        &mut self,
        mut board: Board,
        at: usize,
        kind: Work,
        form: Option<&Form>,
    ) -> Result<Report, String> {
        let work = board
            .findings
            .get(at)
            .and_then(|finding| finding.order(kind, form))
            .ok_or(CHANGED)?;
        let action = Call::Ask { work: work.clone() };
        let (reply, start) = match self.defense_call(Some(board.share), action, None).await? {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Refused(refusal) => return self.defense_refused(&refusal),
            Answer::Lost => return Err(UNAVAILABLE.into()),
        };
        board.checked = reply.checked_at;
        board.until = None;
        board.stage = match reply.result {
            Outcome::Review {
                review,
                review_until,
            } => {
                let end = reply.expires_at.min(review_until);
                let until = projection_deadline(start, reply.checked_at, end)?;
                let until = self.valid_until.map_or(until, |lease| lease.min(until));
                self.valid_until = Some(until);
                Stage::Review(
                    at,
                    Order {
                        work,
                        kind,
                        limits: form.map_or_else(Vec::new, |form| self.defense_review_limits(form)),
                        review,
                        review_until,
                        until,
                    },
                )
            }
            // The same work is already open. Nothing new was stored.
            Outcome::Work { state } => Stage::Sent(
                at,
                Sent {
                    work,
                    kind,
                    answer: Heard::State(state),
                },
            ),
            result => return self.defense_outcome(result),
        };
        self.defense_board(board)
    }

    /// Sends the previewed order once. A lost answer keeps it, only to ask how
    /// far it is.
    async fn defense_start(
        &mut self,
        mut board: Board,
        at: usize,
        order: Order,
    ) -> Result<Report, String> {
        let (action, mut sent, until) = order.start();
        sent.answer = match self
            .defense_call(Some(board.share), action, Some(until))
            .await?
        {
            Answer::Reply(reply, _) => match reply.result {
                Outcome::Work { state } => Heard::State(state),
                result => return self.defense_outcome(result),
            },
            Answer::Lost => Heard::Lost,
            Answer::Refused(_) => return Err(UNAVAILABLE.into()),
        };
        board.until = None;
        board.stage = Stage::Sent(at, sent);
        self.defense_board(board)
    }

    /// Asks again and never starts. A review in the answer is dropped, because
    /// it would be for new work.
    async fn defense_state(
        &mut self,
        mut board: Board,
        at: usize,
        mut sent: Sent,
    ) -> Result<Report, String> {
        let action = Call::Ask {
            work: sent.work.clone(),
        };
        sent.answer = match self.defense_call(Some(board.share), action, None).await {
            Ok(Answer::Reply(reply, _)) => match reply.result {
                Outcome::Work { state } => Heard::State(state),
                Outcome::Review { .. } => Heard::NotOpen,
                result => return self.defense_outcome(result),
            },
            Ok(Answer::Refused(refusal)) => return self.defense_refused(&refusal),
            // An error would drop the order, and then nobody could ask again.
            Ok(Answer::Lost) | Err(_) => Heard::Lost,
        };
        board.stage = Stage::Sent(at, sent);
        self.defense_board(board)
    }

    fn defense_changed(&self) -> &'static str {
        self.label(
            "uia_defense.changed",
            "The state on the server has changed. Nothing was sent. Open it again.",
        )
    }

    /// One sentence and the way back to a fresh read.
    fn defense_notice(&self, status: &str, text: String) -> Result<Report, String> {
        let mut report = self.report(title(self.language), json!({ "status": status }))?;
        report.view.rows.push(text);
        report.view.options.push(OptionRow {
            label: self.label("uia_defense.refresh", "Read again").into(),
            command: Command::Domain(Domain::Defense(Action::Open)),
            confirmation: None,
        });
        Ok(report)
    }

    fn defense_outcome(&self, result: Outcome) -> Result<Report, String> {
        match result {
            Outcome::Applied { replay: false, .. } => self.defense_notice(
                "applied",
                self.label("personal.review_done", "Change saved").into(),
            ),
            Outcome::Applied { replay: true, .. } => self.defense_notice(
                "applied",
                self.label(
                    "uia_defense.applied_before",
                    "This change was already saved.",
                )
                .into(),
            ),
            Outcome::Overlap { display_name, .. } => self.defense_notice(
                "overlap",
                self.translated(
                    "uia_defense.overlap",
                    "{name} already accompanies some of these findings. Nothing was changed.",
                    &[("name", &display_name)],
                ),
            ),
            Outcome::Conflict {} => self.defense_notice(
                "conflict",
                self.label(
                    "personal.review_changed",
                    "Revision changed. Reopen the current view.",
                )
                .into(),
            ),
            Outcome::Protected {} => self.defense_notice(
                "protected",
                self.label(
                    "uia_defense.protected",
                    "The server cannot verify its protection data, or its rules do not allow this. Nothing was changed.",
                )
                .into(),
            ),
            Outcome::Work { state } => {
                self.defense_notice("work", work_state(self.language, state).into())
            }
            // Answers to requests that this page never sends.
            Outcome::View { .. }
            | Outcome::Review { .. }
            | Outcome::Checks { .. }
            | Outcome::Learning { .. }
            | Outcome::Proposed { .. }
            | Outcome::Settled { .. }
            | Outcome::Missing { .. } => Err(UNAVAILABLE.into()),
        }
    }

    /// An error would drop the selection, although the chat itself still works.
    fn defense_refused(&mut self, refusal: &Refusal) -> Result<Report, String> {
        match refusal {
            Refusal::NotOffered => {
                self.defense.refused = true;
                let mut report =
                    self.report(title(self.language), json!({ "status": "not_offered" }))?;
                report.view.rows.push(
                    self.label(
                        "uia_defense.not_offered",
                        "This server does not offer this function to this device. The server needs a harw version with server protection and a running gateway. This device must be an owner device with chat access.",
                    )
                    .into(),
                );
                Ok(report)
            }
            Refusal::NotShared => {
                let mut report = self.defense_notice(
                    "not_shared",
                    self.label(
                        "uia_defense.not_shared",
                        "This function is not enabled for this device. Run this on the server, check the preview, then repeat it with the --confirm value shown:",
                    )
                    .into(),
                )?;
                report.view.rows.push(self.defense_command()?);
                report.view.rows.push(
                    self.label(
                        "uia_defense.share_modes",
                        "With “read” instead of “manage” this device can only view. With “off” the access ends.",
                    )
                    .into(),
                );
                Ok(report)
            }
            Refusal::NoWork => self.defense_notice(
                "work_unsupported",
                self.label(
                    "uia_defense.work_unsupported",
                    "Asking for work is not available on this server.",
                )
                .into(),
            ),
        }
    }

    fn defense_read_only(&self) -> Result<String, String> {
        Ok(format!(
            "{}\n{}",
            self.label(
                "uia_defense.read_only",
                "View only. To allow changes from this device, run this on the server and confirm its preview:",
            ),
            self.defense_command()?
        ))
    }

    /// Runs on the server only. It is shown and never executed here.
    fn defense_command(&self) -> Result<String, String> {
        Ok(format!(
            "harw dod assistant --owner-device {} --instance {} share --access manage",
            self.source.enrollment.local.node_id().as_str(),
            self.selected()?.instance.key.instance_id.as_str(),
        ))
    }

    fn defense_span(&self, secs: u32) -> String {
        let (key, english, count) = if secs > 0 && secs.is_multiple_of(DAY) && secs > DAY {
            ("uia_defense.days", "{count} days", secs / DAY)
        } else if secs > 0 && secs.is_multiple_of(HOUR) {
            ("uia_defense.hours", "{count} h", secs / HOUR)
        } else if secs > 0 && secs.is_multiple_of(60) {
            ("uia_defense.minutes", "{count} min", secs / 60)
        } else {
            ("uia_defense.seconds", "{count} s", secs)
        };
        self.translated(key, english, &[("count", &count.to_string())])
    }

    fn defense_until(&self, end: Timestamp) -> String {
        if end == Timestamp::MAX {
            self.label("uia_defense.until_revoked", "Until revoked")
                .to_owned()
        } else {
            end.to_string()
        }
    }

    fn defense_scope(&self, scope: &Scope, lines: &mut Vec<String>) {
        let rules = self.label("uia_defense.rules", "Rules");
        let classes = self.label("uia_defense.classes", "Kinds of findings");
        let sources = self.label("uia_defense.sources", "Sources");
        for (label, rows) in [(rules, &scope.rules), (classes, &scope.classes)] {
            if !rows.is_empty() {
                lines.push(format!("{label}: {}", rows.join(", ")));
            }
        }
        let names = if scope.sources.is_empty() {
            self.label("uia_defense.sources_all", "All sources")
                .to_owned()
        } else {
            scope.sources.join(", ")
        };
        lines.push(format!("{sources}: {names}"));
    }

    /// Every limit with the step that moves it on.
    fn defense_limits(&self, policy: &Policy) -> [(Step, String); 8] {
        let contact = &policy.contact;
        let tokens = if policy.max_tokens == 0 {
            self.label("uia_defense.tokens_none", "0 · No model is used")
                .to_owned()
        } else {
            policy.max_tokens.to_string()
        };
        let quiet = contact.quiet.as_ref().map_or_else(
            || self.label("uia_defense.nothing", "None").to_owned(),
            |quiet| {
                format!(
                    "{}–{} · {}",
                    clock(quiet.from_minute),
                    clock(quiet.until_minute),
                    quiet.time_zone
                )
            },
        );
        let retention = policy.retain_secs.map_or_else(
            || {
                self.label("uia_defense.retention_host", "As set on the server")
                    .to_owned()
            },
            |secs| self.defense_span(secs),
        );
        let row = |step, label: &str, value: String| (step, format!("{label}: {value}"));
        [
            row(
                Step::Cadence,
                self.label("uia_defense.cadence", "Time between two checks"),
                self.defense_span(policy.cadence_secs),
            ),
            row(
                Step::Runs,
                self.label("uia_defense.runs", "Checks in total until new terms"),
                policy.max_runs.to_string(),
            ),
            row(
                Step::Tokens,
                self.label("uia_defense.tokens", "Tokens in total until new terms"),
                tokens,
            ),
            row(
                Step::Parallel,
                self.label("uia_defense.parallel", "Checks at the same time"),
                policy.concurrency.to_string(),
            ),
            row(
                Step::Interval,
                self.label("uia_defense.interval", "Time between optional messages"),
                self.defense_span(contact.min_interval_secs),
            ),
            row(
                Step::Severity,
                self.label(
                    "uia_defense.severity",
                    "Optional messages from this severity",
                ),
                severity(self.language, contact.severity_floor).to_owned(),
            ),
            row(
                Step::Quiet,
                self.label("uia_defense.quiet", "Quiet hours"),
                quiet,
            ),
            row(
                Step::Retention,
                self.label("uia_defense.retention", "Retention period"),
                retention,
            ),
        ]
    }

    fn defense_processor(&self, processor: Option<&Processor>) -> String {
        let label = self.label("uia_defense.processor", "Processing");
        processor.map_or_else(
            || {
                format!(
                    "{label}: {}",
                    self.label(
                        "uia_defense.processor_local",
                        "Local, without a model. The data stays on this server.",
                    )
                )
            },
            |processor| {
                format!(
                    "{label}: {} · {} · {}",
                    processor.route,
                    processor.model,
                    self.translated(
                        "uia_defense.destination",
                        "Data goes to {place}",
                        &[("place", &processor.destination)],
                    )
                )
            },
        )
    }

    fn defense_duties(&self, duties: &[Duty]) -> String {
        if duties.is_empty() {
            return self
                .label("uia_defense.observe_only", "Observe only")
                .to_owned();
        }
        let names: Vec<_> = duties
            .iter()
            .map(|item| duty(self.language, *item))
            .collect();
        names.join(", ")
    }

    fn defense_number(&self, index: usize) -> String {
        self.translated(
            "uia_defense.assignment",
            "Assignment {number}",
            &[("number", &(index + 1).to_string())],
        )
    }

    fn defense_assignment(&self, index: usize, row: &Assignment) -> String {
        let ends = self.label("uia_defense.end", "Ends");
        let mut lines = vec![self.defense_number(index)];
        self.defense_scope(&row.scope, &mut lines);
        if let Some(policy) = &row.policy {
            lines.extend(self.defense_limits(policy).map(|(_, text)| text));
        } else {
            lines.push(
                self.label(
                    "uia_defense.older",
                    "Older assignment without stored limits. A change starts from the default values.",
                )
                .into(),
            );
        }
        lines.push(self.defense_processor(row.processor.as_ref()));
        lines.push(format!("{ends}: {}", self.defense_until(row.expires_at)));
        if let Some(grant) = &row.grant {
            lines.push(format!(
                "{}: {} · {ends}: {}",
                self.label("uia_defense.effective", "Effective duties"),
                self.defense_duties(&grant.duties),
                self.defense_until(grant.expires_at)
            ));
        } else {
            lines.push(
                self.label(
                    "uia_defense.no_grant",
                    "No duties granted. The assistant has no rights on these findings.",
                )
                .into(),
            );
        }
        lines.join("\n")
    }

    /// Exactly the previewed change, never the draft.
    fn defense_summary(&self, view: &AssistantDefenseView, change: &Change) -> String {
        let ends = self.label("uia_defense.end", "Ends");
        let (id, action) = match change {
            Change::Assign { id: None, .. } => {
                (None, self.label("uia_defense.new", "New assignment"))
            }
            Change::Assign { id, .. } => (
                id.as_ref(),
                self.label("uia_defense.change_terms", "Change terms"),
            ),
            Change::Grant { id, .. } => (
                Some(id),
                self.label("uia_defense.change_duties", "Change duties"),
            ),
            Change::Revoke { id, .. } => (
                Some(id),
                self.label("uia_defense.withdraw", "Withdraw all duties"),
            ),
            Change::Unassign { id, .. } => (
                Some(id),
                self.label("uia_defense.unassign", "End assignment"),
            ),
        };
        let row = id.and_then(|id| {
            view.assignments
                .iter()
                .enumerate()
                .find(|(_, row)| row.id == *id)
        });
        let mut lines = vec![row.map_or_else(
            || action.to_owned(),
            |(index, _)| format!("{} · {action}", self.defense_number(index)),
        )];
        match change {
            Change::Assign {
                scope,
                policy,
                processor,
                expires_at,
                ..
            } => {
                self.defense_scope(scope, &mut lines);
                lines.extend(self.defense_limits(policy).map(|(_, text)| text));
                lines.push(self.defense_processor(processor.as_ref()));
                lines.push(format!("{ends}: {}", self.defense_until(*expires_at)));
                lines.push(self.defense_ends_duties().into());
            }
            Change::Grant {
                duties, expires_at, ..
            } => {
                if let Some((_, row)) = row {
                    self.defense_scope(&row.scope, &mut lines);
                }
                lines.push(self.defense_duties(duties));
                lines.push(format!("{ends}: {}", self.defense_until(*expires_at)));
                lines.push(self.defense_replaces().into());
            }
            Change::Revoke { .. } => lines.push(
                self.label(
                    "uia_defense.withdraw_effect",
                    "The assignment stays, but the assistant loses all rights on these findings.",
                )
                .into(),
            ),
            Change::Unassign { .. } => lines.push(
                self.label(
                    "uia_defense.unassign_effect",
                    "The assignment and all of its duties end.",
                )
                .into(),
            ),
        }
        lines.join("\n")
    }

    fn defense_ends_duties(&self) -> &'static str {
        self.label(
            "uia_defense.ends_duties",
            "This grants no rights and ends all earlier duties. You choose duties in a second step.",
        )
    }

    fn defense_replaces(&self) -> &'static str {
        self.label(
            "uia_defense.replaces_duties",
            "These duties replace all earlier ones.",
        )
    }

    /// Renders the page under a new token and keeps it as the only current one.
    fn defense_page(&mut self, mut page: Page) -> Result<Report, String> {
        self.defense.rendered = self.defense.rendered.checked_add(1).ok_or(CHANGED)?;
        page.token = digest(&(
            "harw.cli.defense/v1",
            self.store.binding(),
            selection_review(self.selected()?)?,
            page.grant,
            page.share,
            page.checked,
            self.defense.rendered,
        ))?;
        let status = match (&page.pending, &page.draft) {
            (Some(_), _) => "review",
            (None, Some(_)) => "draft",
            (None, None) => "view",
        };
        let mut report = self.report(
            title(self.language),
            json!({
                "status": status, "assignments": page.view.assignments.len(),
                "writable": page.writable, "checked_at": page.checked,
            }),
        )?;
        match (&page.pending, &page.draft) {
            (Some(pending), _) => self.defense_review(&mut report, &page, pending),
            (None, Some(Draft::Terms(terms))) => self.defense_terms(&mut report, &page, terms),
            (
                None,
                Some(Draft::Duties {
                    row,
                    duties,
                    lifetime,
                }),
            ) => {
                let assignment = page.row(*row).ok_or(CHANGED)?;
                self.defense_duty_form(
                    &mut report,
                    &page.token,
                    (*row, assignment),
                    duties,
                    *lifetime,
                );
            }
            (None, Some(Draft::Withdraw(_) | Draft::End(_))) => return Err(CHANGED.into()),
            (None, None) => self.defense_overview(&mut report, &page)?,
        }
        report.view.options.push(OptionRow {
            label: self.label("uia_defense.refresh", "Read again").into(),
            command: Command::Domain(Domain::Defense(Action::Open)),
            confirmation: None,
        });
        self.defense.page = Some(page);
        Ok(report)
    }

    fn defense_overview(&self, report: &mut Report, page: &Page) -> Result<(), String> {
        if page.view.assignments.is_empty() {
            report.view.rows.push(
                self.label(
                    "uia_defense.none_assigned",
                    "No assistant assignment. This assistant does not accompany any security findings.",
                )
                .into(),
            );
        }
        for (index, row) in page.view.assignments.iter().enumerate() {
            report.view.rows.push(self.defense_assignment(index, row));
        }
        if !page.view.assignments.is_empty() {
            report.view.rows.push(self.defense_mandatory().into());
        }
        let mut only = vec![
            self.label(
                "uia_defense.human_only",
                "Only you can do this. No assistant receives these rights:",
            )
            .to_owned(),
        ];
        only.extend(
            page.view
                .human_only
                .iter()
                .map(|action| format!("– {}", human(self.language, *action))),
        );
        report.view.rows.push(only.join("\n"));
        if !page.writable {
            report.view.rows.push(self.defense_read_only()?);
            return Ok(());
        }
        if page.may_create() {
            let label = self.label("uia_defense.new", "New assignment");
            offer(report, &page.token, label.into(), Step::New);
        }
        for (index, row) in page.view.assignments.iter().enumerate() {
            let number = self.defense_number(index);
            let mut add = |label: &str, step| {
                offer(report, &page.token, format!("{number} · {label}"), step);
            };
            add(
                self.label("uia_defense.change_terms", "Change terms"),
                Step::Terms(index),
            );
            add(
                self.label("uia_defense.change_duties", "Change duties"),
                Step::Duties(index),
            );
            if row.grant.is_some() {
                add(
                    self.label("uia_defense.withdraw", "Withdraw all duties"),
                    Step::Withdraw(index),
                );
            }
            add(
                self.label("uia_defense.unassign", "End assignment"),
                Step::End(index),
            );
        }
        if page
            .view
            .assignments
            .iter()
            .any(|row| !offers(row).is_empty())
        {
            report.view.options.extend(self.defense_findings_row());
        }
        Ok(())
    }

    /// Renders the findings under a new token, like [`Self::defense_page`].
    fn defense_board(&mut self, mut board: Board) -> Result<Report, String> {
        self.defense.rendered = self.defense.rendered.checked_add(1).ok_or(CHANGED)?;
        board.token = digest(&(
            "harw.cli.defense.work/v1",
            self.store.binding(),
            selection_review(self.selected()?)?,
            board.grant,
            board.share,
            board.checked,
            self.defense.rendered,
        ))?;
        let status = match &board.stage {
            Stage::List => "findings",
            Stage::Kinds(_) | Stage::Form(..) => "work_draft",
            Stage::Review(..) => "work_review",
            Stage::Sent(_, sent) => match sent.answer {
                Heard::State(_) => "work",
                Heard::Lost => "work_lost",
                Heard::NotOpen => "work_not_open",
            },
        };
        let mut report = self.report(
            title(self.language),
            json!({ "status": status, "findings": board.findings.len() }),
        )?;
        if let Some(until) = board.until {
            report.view.valid_until =
                Some(report.view.valid_until.map_or(until, |end| end.min(until)));
        }
        match &board.stage {
            Stage::List => self.defense_finding_list(&mut report, &board),
            Stage::Kinds(at) => {
                let finding = board.findings.get(*at).ok_or(CHANGED)?;
                report.view.rows.push(self.defense_finding(*at, finding));
                for kind in finding.offers() {
                    let label = work(self.language, *kind).into();
                    offer(&mut report, &board.token, label, Step::Ask(*kind));
                }
            }
            Stage::Form(at, form) => {
                let finding = board.findings.get(*at).ok_or(CHANGED)?;
                report.view.rows.push(self.defense_finding(*at, finding));
                self.defense_review_form(&mut report, &board.token, form);
            }
            Stage::Review(at, order) => {
                let finding = board.findings.get(*at).ok_or(CHANGED)?;
                self.defense_order(&mut report, &board.token, (*at, finding), order);
            }
            Stage::Sent(at, sent) => {
                let finding = board.findings.get(*at).ok_or(CHANGED)?;
                self.defense_sent(&mut report, &board.token, (*at, finding), sent);
            }
        }
        report.view.options.push(match &board.stage {
            Stage::List => self.defense_findings_option("uia_defense.refresh", "Read again"),
            Stage::Kinds(_) | Stage::Form(..) | Stage::Review(..) | Stage::Sent(..) => {
                self.defense_back()
            }
        });
        self.defense.board = Some(board);
        Ok(report)
    }

    fn defense_back(&self) -> OptionRow {
        self.defense_findings_option("uia_defense.work_back", "Back to the findings")
    }

    /// Position and rule. The assignment is named only if it is certain.
    fn defense_finding(&self, index: usize, finding: &Finding) -> String {
        let name = self.translated(
            "uia_defense.work_finding",
            "Finding {number}: {rule}",
            &[
                ("number", &(index + 1).to_string()),
                ("rule", &finding.rule),
            ],
        );
        match &finding.terms {
            Some(terms) => format!("{name} · {}", self.defense_number(terms.index)),
            None => name,
        }
    }

    fn defense_finding_list(&self, report: &mut Report, board: &Board) {
        if board.findings.is_empty() {
            report.view.rows.push(
                self.label(
                    "uia_defense.work_no_findings",
                    "No current finding is visible for this assistant.",
                )
                .into(),
            );
        }
        for (index, finding) in board.findings.iter().enumerate() {
            let name = self.defense_finding(index, finding);
            if finding.offers().is_empty() {
                report.view.rows.push(format!(
                    "{name}\n{}",
                    self.label(
                        "uia_defense.work_no_duty",
                        "No effective duty allows work on this finding from here.",
                    )
                ));
            } else {
                offer(report, &board.token, name, Step::Finding(index));
            }
        }
    }

    fn defense_review_tokens(&self, count: u32) -> String {
        self.translated(
            "uia_defense.work_review_tokens",
            "Tokens: {count}",
            &[("count", &count.to_string())],
        )
    }

    fn defense_review_time(&self, secs: u32) -> String {
        self.translated(
            "uia_defense.work_review_time",
            "Time: {span}",
            &[("span", &self.defense_span(secs))],
        )
    }

    fn defense_review_form(&self, report: &mut Report, token: &str, form: &Form) {
        report.view.rows.push(
            self.label(
                "uia_defense.work_pick_reviewer",
                "Choose the assistant for the second review and its limits.",
            )
            .into(),
        );
        for (index, (_, name)) in form.peers.iter().enumerate() {
            let text = check(form.reviewer == Some(index), name);
            offer(report, token, text, Step::Reviewer(index));
        }
        let tokens = self.defense_review_tokens(form.max_tokens);
        offer(report, token, tokens, Step::ReviewTokens);
        let time = self.defense_review_time(form.wall_secs);
        offer(report, token, time, Step::ReviewTime);
        if form.reviewer.is_some() {
            self.defense_check_row(report, token);
        }
    }

    fn defense_review_limits(&self, form: &Form) -> Vec<String> {
        let name = form
            .reviewer
            .and_then(|at| form.peers.get(at))
            .map_or("", |(_, name)| name.as_str());
        vec![
            self.translated(
                "uia_defense.work_reviewer",
                "Second review by {name}",
                &[("name", name)],
            ),
            self.defense_review_tokens(form.max_tokens),
            self.defense_review_time(form.wall_secs),
        ]
    }

    /// Exactly the previewed work, first as text and then as the one control.
    fn defense_order(
        &self,
        report: &mut Report,
        token: &str,
        (index, finding): (usize, &Finding),
        order: &Order,
    ) {
        let mut lines = vec![
            self.defense_finding(index, finding),
            work(self.language, order.kind).to_owned(),
            work_effect(self.language, order.kind).to_owned(),
        ];
        if order.kind == Work::Assess {
            let processor = finding
                .terms
                .as_ref()
                .and_then(|terms| terms.processor.as_ref());
            lines.push(self.defense_processor(processor));
        }
        lines.extend(order.limits.iter().cloned());
        lines.push(
            self.label(
                "uia_defense.work_limits",
                "Nothing is isolated, paused or answered by this. The order waits at most 15 minutes for the limits of the assignment.",
            )
            .into(),
        );
        let summary = lines.join("\n");
        let start = self.label("uia_defense.work_start", "Start this work");
        report.view.rows.push(summary.clone());
        report.view.rows.push(self.translated(
            "uia_defense.confirm_until",
            "Confirm by {time}",
            &[("time", &order.review_until.to_string())],
        ));
        report.view.options.push(OptionRow {
            label: start.into(),
            command: Command::Domain(Domain::Defense(Action::Step {
                review: token.to_owned(),
                step: Step::Confirm,
            })),
            confirmation: Some(format!("{summary}\n\n{start}?")),
        });
    }

    fn defense_sent(
        &self,
        report: &mut Report,
        token: &str,
        (index, finding): (usize, &Finding),
        sent: &Sent,
    ) {
        report.view.rows.push(format!(
            "{}\n{}",
            self.defense_finding(index, finding),
            work(self.language, sent.kind)
        ));
        let text = match sent.answer {
            Heard::State(state) => work_state(self.language, state),
            Heard::Lost => self.label(
                "uia_defense.work_lost",
                "The answer was lost. The order may have been stored. Ask only for its state.",
            ),
            Heard::NotOpen => self.label(
                "uia_defense.work_not_open",
                "No open order for this work. It was either never stored or has already ended. Look at the finding first.",
            ),
        };
        report.view.rows.push(text.into());
        if sent.open() {
            let label = self.label("uia_defense.work_ask_state", "Ask for the state");
            offer(report, token, label.into(), Step::State);
        }
    }

    fn defense_mandatory(&self) -> &'static str {
        self.label(
            "uia_defense.mandatory",
            "Mandatory alerts always arrive. These limits do not apply to them.",
        )
    }

    fn defense_terms(&self, report: &mut Report, page: &Page, terms: &Terms) {
        let heading = terms.row.map_or_else(
            || self.label("uia_defense.new", "New assignment").to_owned(),
            |index| {
                format!(
                    "{} · {}",
                    self.defense_number(index),
                    self.label("uia_defense.change_terms", "Change terms")
                )
            },
        );
        report.view.rows.push(heading);
        if terms
            .row
            .and_then(|index| page.row(index))
            .is_some_and(|row| row.policy.is_none())
        {
            report.view.rows.push(
                self.label(
                    "uia_defense.older",
                    "Older assignment without stored limits. A change starts from the default values.",
                )
                .into(),
            );
        }
        report.view.rows.push(self.defense_ends_duties().into());
        report.view.rows.push(self.defense_mandatory().into());
        let token = &page.token;
        let [rules, classes, sources] = page.names(terms.row);
        let groups: [(&str, &[String], &[String], fn(usize) -> Step); 3] = [
            (
                self.label("uia_defense.rules", "Rules"),
                &rules,
                &terms.scope.rules,
                Step::Rule,
            ),
            (
                self.label("uia_defense.classes", "Kinds of findings"),
                &classes,
                &terms.scope.classes,
                Step::Class,
            ),
            (
                self.label("uia_defense.sources", "Sources"),
                &sources,
                &terms.scope.sources,
                Step::Source,
            ),
        ];
        for (label, offered, chosen, step) in groups {
            for (index, name) in offered.iter().enumerate() {
                let text = check(chosen.contains(name), &format!("{label} · {name}"));
                offer(report, token, text, step(index));
            }
        }
        if terms.scope.sources.is_empty() {
            report.view.rows.push(format!(
                "{}: {}",
                self.label("uia_defense.sources", "Sources"),
                self.label("uia_defense.sources_all", "All sources")
            ));
        }
        for (step, text) in self.defense_limits(&terms.policy) {
            offer(report, token, text, step);
        }
        let processor = self.defense_processor(terms.processor.as_ref());
        if page.view.choices.processors.is_empty() || terms.policy.max_tokens == 0 {
            report.view.rows.push(processor);
        } else {
            offer(report, token, processor, Step::Processor);
        }
        let end = terms.lifetime.map_or_else(
            || self.defense_until(Timestamp::MAX),
            |secs| self.defense_span(secs),
        );
        self.defense_end(report, token, &end);
        if terms.scope.valid() {
            self.defense_check_row(report, token);
        } else {
            report.view.rows.push(
                self.label(
                    "uia_defense.incomplete",
                    "Choose at least one rule or kind of finding and at most 16 per list.",
                )
                .into(),
            );
        }
    }

    fn defense_end(&self, report: &mut Report, token: &str, value: &str) {
        let label = self.label("uia_defense.end", "Ends");
        offer(report, token, format!("{label}: {value}"), Step::Lifetime);
    }

    fn defense_check_row(&self, report: &mut Report, token: &str) {
        let label = self.label("uia_defense.check", "Check on the server");
        offer(report, token, label.into(), Step::Check);
    }

    fn defense_duty_form(
        &self,
        report: &mut Report,
        token: &str,
        (index, row): (usize, &Assignment),
        duties: &[Duty],
        lifetime: Option<u32>,
    ) {
        let mut lines = vec![format!(
            "{} · {}",
            self.defense_number(index),
            self.label("uia_defense.change_duties", "Change duties")
        )];
        self.defense_scope(&row.scope, &mut lines);
        lines.push(format!(
            "{}: {}",
            self.label("uia_defense.end", "Ends"),
            self.defense_until(row.expires_at)
        ));
        report.view.rows.push(lines.join("\n"));
        report.view.rows.push(self.defense_replaces().into());
        if row.policy.is_none() {
            report.view.rows.push(
                self.label(
                    "uia_defense.older_duties",
                    "Some duties need stored limits. Save new terms first to offer them.",
                )
                .into(),
            );
        }
        for item in DUTIES {
            if row.policy.is_some() || !needs_limits(item) {
                let text = check(duties.contains(&item), duty(self.language, item));
                offer(report, token, text, Step::Duty(item));
            }
        }
        if duties.is_empty() {
            report.view.rows.push(self.defense_duties(duties));
        }
        let end = lifetime.map_or_else(
            || {
                if row.expires_at == Timestamp::MAX {
                    self.defense_until(row.expires_at)
                } else {
                    self.label(
                        "uia_defense.with_assignment",
                        "Together with the assignment",
                    )
                    .to_owned()
                }
            },
            |secs| self.defense_span(secs),
        );
        self.defense_end(report, token, &end);
        // An assignment that ends sooner is compared after the fresh read.
        let blocked = retained(row, duties).filter(|keep| match lifetime {
            Some(secs) => secs > *keep,
            None => row.expires_at == Timestamp::MAX,
        });
        if let Some(keep) = blocked {
            report.view.rows.push(self.translated(
                "uia_defense.learn_retention",
                "Learning must end within the retention period. Choose an end of at most {span}.",
                &[("span", &self.defense_span(keep))],
            ));
        } else {
            self.defense_check_row(report, token);
        }
    }

    fn defense_review(&self, report: &mut Report, page: &Page, pending: &Pending) {
        let summary = self.defense_summary(&page.view, &pending.change);
        let apply = self.label("personal.review_apply", "Apply");
        report.view.rows.push(summary.clone());
        report.view.rows.push(self.translated(
            "uia_defense.confirm_until",
            "Confirm by {time}",
            &[("time", &pending.review_until.to_string())],
        ));
        report.view.options.push(OptionRow {
            label: apply.into(),
            command: Command::Domain(Domain::Defense(Action::Step {
                review: page.token.clone(),
                step: Step::Confirm,
            })),
            confirmation: Some(format!("{summary}\n\n{apply}?")),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harwness_sdk::{AssistantDefenseChoices, AssistantDefenseGrant, AssistantHumanAction};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn assignment(policy: Option<Policy>, expires_at: Timestamp) -> Assignment {
        Assignment {
            id: "ab".repeat(32),
            revision: NonZeroU64::MIN.saturating_add(3),
            scope: Scope {
                rules: vec!["kept.rule".into()],
                classes: Vec::new(),
                sources: Vec::new(),
            },
            policy,
            processor: None,
            expires_at,
            grant: None,
        }
    }

    fn page(rows: Vec<Assignment>) -> Result<Page, jiff::Error> {
        Ok(Page {
            token: "current".into(),
            grant: NonZeroU64::MIN,
            share: NonZeroU64::MIN,
            // The host clock is deliberately not on a whole second.
            checked: Timestamp::from_millisecond(5_000_250)?,
            writable: true,
            view: AssistantDefenseView {
                assignments: rows,
                choices: AssistantDefenseChoices {
                    rules: (0..20).map(|index| format!("rule.{index}")).collect(),
                    classes: vec!["egress".into()],
                    sources: Vec::new(),
                    processors: Vec::new(),
                },
                human_only: AssistantHumanAction::ALL.to_vec(),
            },
            draft: None,
            pending: None,
        })
    }

    fn planned(page: &Page) -> Option<Change> {
        page.change(page.draft.as_ref()?, &page.view, page.checked)
    }

    #[test]
    fn stored_values_stay_until_changed_and_then_follow_the_offers() {
        assert_eq!(next(900, &CADENCES), HOUR);
        assert_eq!(next(DAY, &CADENCES), 900);
        assert_eq!(next(1_234, &CADENCES), 900);
        assert_eq!(next(Some(1), &SPANS), None);
        assert_eq!(next(7, &[]), 7);
        assert_eq!(next(Severity::Critical, &SEVERITIES), Severity::Info);
        let mut terms = Terms::new(None);
        let none = [Vec::new(), Vec::new(), Vec::new()];
        assert!(terms.step(&Step::Quiet, &none, &[], None));
        assert!(terms.policy.contact.quiet.is_none());
        assert!(terms.step(&Step::Quiet, &none, &[], Some("Europe/Berlin")));
        assert!(terms.policy.valid() && terms.policy.contact.quiet.is_some());
        // Without an offered processor only the local handling is left.
        assert!(terms.step(&Step::Tokens, &none, &[], None));
        assert!(terms.step(&Step::Processor, &none, &[], None));
        assert!(terms.processor.is_none());
    }

    #[test]
    fn a_new_assignment_is_unlimited_and_needs_an_offered_name() -> TestResult {
        let mut page = page(Vec::new())?;
        assert!(page.step(&Step::New, None));
        assert!(planned(&page).is_none(), "nothing chosen");
        assert!(!page.step(&Step::Rule(99), None));
        assert!(page.step(&Step::Rule(0), None));
        assert!(matches!(
            planned(&page),
            Some(Change::Assign { id: None, expected: 0, expires_at, .. })
                if expires_at == Timestamp::MAX
        ));
        assert!(page.step(&Step::Lifetime, None));
        assert!(matches!(
            planned(&page),
            Some(Change::Assign { expires_at, .. })
                if expires_at == Timestamp::from_second(5_000 + i64::from(7 * DAY))?
        ));
        for index in 1..17 {
            assert!(page.step(&Step::Rule(index), None));
        }
        assert!(planned(&page).is_none(), "more than 16 names");
        Ok(())
    }

    #[test]
    fn a_changed_host_state_never_merges_into_the_draft() -> TestResult {
        let mut page = page(vec![assignment(Some(defaults()), Timestamp::MAX)])?;
        assert!(page.step(&Step::Terms(0), None));
        // The own name stays usable although the host no longer offers it.
        assert!(matches!(
            planned(&page),
            Some(Change::Assign {
                id: Some(_),
                expected: 4,
                ..
            })
        ));
        let draft = page.draft.clone().ok_or("draft")?;
        let mut fresh = page.view.clone();
        if let Some(row) = fresh.assignments.first_mut() {
            row.revision = row.revision.saturating_add(1);
        }
        assert!(page.change(&draft, &fresh, page.checked).is_none());
        fresh.assignments.clear();
        assert!(page.change(&draft, &fresh, page.checked).is_none());
        assert!(!page.step(&Step::Terms(1), None));
        page.writable = false;
        assert!(!page.step(&Step::Terms(0), None));
        Ok(())
    }

    #[test]
    fn duties_end_with_the_assignment_and_learning_with_the_retention() -> TestResult {
        let last = Timestamp::from_second(5_000 + i64::from(DAY))?;
        let mut limited = page(vec![assignment(Some(defaults()), last)])?;
        assert!(limited.step(&Step::Duties(0), None));
        for _ in 0..2 {
            assert!(matches!(
                planned(&limited),
                Some(Change::Grant { expires_at, expected: 4, .. }) if expires_at == last
            ));
            assert!(limited.step(&Step::Lifetime, None));
        }
        let mut policy = defaults();
        policy.retain_secs = Some(2 * DAY);
        let mut retained = page(vec![assignment(Some(policy), Timestamp::MAX)])?;
        assert!(retained.step(&Step::Duties(0), None));
        assert!(retained.step(&Step::Duty(Duty::Learn), None));
        assert!(planned(&retained).is_none());
        // 7, 30 and 90 days are too long. The retention period itself fits.
        for _ in 0..3 {
            assert!(retained.step(&Step::Lifetime, None));
            assert!(planned(&retained).is_none());
        }
        assert!(retained.step(&Step::Lifetime, None));
        assert!(planned(&retained).is_some());
        Ok(())
    }

    #[test]
    fn an_older_assignment_offers_no_duty_that_needs_limits() -> TestResult {
        let mut page = page(vec![assignment(None, Timestamp::MAX)])?;
        assert!(page.step(&Step::Duties(0), None));
        for duty in DUTIES {
            assert_eq!(page.step(&Step::Duty(duty), None), !needs_limits(duty));
        }
        assert!(planned(&page).is_some());
        Ok(())
    }

    #[test]
    fn withdrawing_needs_a_grant_and_no_choices() -> TestResult {
        let mut page = page(vec![assignment(None, Timestamp::MAX)])?;
        page.view.choices.rules.clear();
        page.view.choices.classes.clear();
        assert!(!page.may_create());
        let change = |page: &Page, draft| page.change(&draft, &page.view, page.checked);
        assert!(change(&page, Draft::Withdraw(0)).is_none());
        assert!(matches!(
            change(&page, Draft::End(0)),
            Some(Change::Unassign { expected: 4, .. })
        ));
        if let Some(row) = page.view.assignments.first_mut() {
            row.grant = Some(AssistantDefenseGrant {
                revision: NonZeroU64::MIN,
                duties: Vec::new(),
                expires_at: Timestamp::MAX,
            });
        }
        assert!(matches!(
            change(&page, Draft::Withdraw(0)),
            Some(Change::Revoke { expected: 4, .. })
        ));
        assert!(change(&page, Draft::Withdraw(1)).is_none());
        Ok(())
    }

    #[test]
    fn only_a_refused_release_is_told_apart_from_other_failures() {
        for kind in [
            RemoteCallErrorKind::AuthorityRevoked,
            RemoteCallErrorKind::AuthorityDenied,
        ] {
            assert!(matches!(
                refusal(&SdkError::RemoteCall(kind)),
                Some(Refusal::NotShared)
            ));
        }
        for kind in [RemoteCallErrorKind::Transport, RemoteCallErrorKind::Busy] {
            assert!(refusal(&SdkError::RemoteCall(kind)).is_none());
        }
    }

    fn granted(grant: u64, duties: Vec<Duty>) -> Option<AssistantDefenseGrant> {
        Some(AssistantDefenseGrant {
            revision: NonZeroU64::new(grant)?,
            duties,
            expires_at: Timestamp::MAX,
        })
    }

    fn incident(rule: &str, grant: u64) -> AssignedIncident {
        AssignedIncident {
            finding_id: "00000000-0000-4000-8000-000000000001".into(),
            record_digest: "cd".repeat(32),
            rule: rule.into(),
            assistant_instance: "one".into(),
            assistant_name: "Sol".into(),
            source: "A".into(),
            coordinator_epoch: 1,
            sentinel: "00000000-0000-4000-8000-000000000002".into(),
            sequence: 9,
            // The revision of the terms, not the one of the state.
            assignment_revision: 1,
            grant_revision: grant,
            expires_unix: 1_900_000_000,
            advice: harwness_sdk::AssignmentAdvice::MonitorOnly,
            ticket: None,
        }
    }

    #[test]
    fn a_finding_is_bound_by_its_grant_and_expects_the_state_revision() -> TestResult {
        let mut row = assignment(Some(defaults()), Timestamp::MAX);
        row.grant = granted(7, vec![Duty::Recommend]);
        let mut view = page(vec![row.clone()])?.view;
        let known = incident("kept.rule", 7);
        let listed = findings(&view, &[&known]);
        let order = listed[0].order(Work::Recommend, None).ok_or("order")?;
        assert_eq!(order.expected.get(), 4);
        assert!(order.id == row.id && order.record_digest == known.record_digest);
        assert!(listed[0].order(Work::Analyze, None).is_none());
        // Another grant or rule is listed, but nothing can be asked for.
        for other in [incident("kept.rule", 6), incident("other.rule", 7)] {
            let listed = findings(&view, &[&other]);
            assert_eq!(listed.len(), 1);
            assert!(listed[0].terms.is_none() && listed[0].offers().is_empty());
        }
        // Two possible assignments are as good as none.
        row.id = "ef".repeat(32);
        view.assignments.push(row);
        assert!(findings(&view, &[&known])[0].terms.is_none());
        Ok(())
    }

    #[test]
    fn every_kind_of_work_needs_its_own_duty() {
        let mut row = assignment(Some(defaults()), Timestamp::MAX);
        assert!(offers(&row).is_empty());
        for (duty, expected) in [
            (Duty::Orient, vec![Work::SecondReview]),
            (Duty::Recommend, vec![Work::Recommend, Work::SecondReview]),
            (Duty::Analyze, vec![Work::Analyze]),
            (Duty::Custody, vec![Work::FindingRecord, Work::DefenseAudit]),
            (Duty::Notify, Vec::new()),
            (Duty::Recover, Vec::new()),
        ] {
            row.grant = granted(7, vec![duty]);
            assert_eq!(offers(&row), expected);
        }
        // Without a chosen model there is nobody who could assess.
        row.grant = granted(7, vec![Duty::Orient]);
        row.processor = Some(Processor {
            route: "route".into(),
            model: "model".into(),
            destination: "place".into(),
            revision: NonZeroU64::MIN,
        });
        assert_eq!(offers(&row), [Work::Assess, Work::SecondReview]);
    }

    #[test]
    fn a_second_review_needs_a_listed_reviewer() -> TestResult {
        let mut row = assignment(Some(defaults()), Timestamp::MAX);
        row.grant = granted(7, vec![Duty::Orient]);
        let view = page(vec![row])?.view;
        let listed = findings(&view, &[&incident("kept.rule", 7)]);
        let peer = AssistantInstanceId::parse("peer-01").map_err(|_| "peer")?;
        let mut form = Form::new(vec![(peer.clone(), "Luna".into())]);
        assert!(listed[0].order(Work::SecondReview, None).is_none());
        assert!(listed[0].order(Work::SecondReview, Some(&form)).is_none());
        assert!(!form.step(&Step::Reviewer(1)));
        assert!(form.step(&Step::Reviewer(0)));
        assert!(form.step(&Step::ReviewTokens) && form.step(&Step::ReviewTime));
        assert!(!form.step(&Step::Confirm));
        let order = listed[0]
            .order(Work::SecondReview, Some(&form))
            .ok_or("order")?;
        assert!(
            order.kind
                == Kind::SecondReview {
                    reviewer: peer,
                    max_tokens: 32_000,
                    wall_secs: 900,
                }
        );
        Ok(())
    }

    #[test]
    fn a_start_repeats_the_previewed_order_and_keeps_it_for_its_state() -> TestResult {
        let mut row = assignment(Some(defaults()), Timestamp::MAX);
        row.grant = granted(7, vec![Duty::Custody]);
        let view = page(vec![row])?.view;
        let work = findings(&view, &[&incident("kept.rule", 7)])[0]
            .order(Work::DefenseAudit, None)
            .ok_or("order")?;
        let (review, review_until) = ("ab".repeat(32), Timestamp::from_second(5_060)?);
        let order = Order {
            work: work.clone(),
            kind: Work::DefenseAudit,
            limits: Vec::new(),
            review: review.clone(),
            review_until,
            until: Instant::now(),
        };
        let (action, sent, _) = order.start();
        assert!(
            action
                == Call::Start {
                    work: work.clone(),
                    review,
                    review_until,
                }
        );
        assert!(sent.work == work && sent.answer == Heard::Lost && sent.open());
        for (answer, open) in [
            (Heard::NotOpen, false),
            (Heard::State(Progress::Queued), true),
            (Heard::State(Progress::Running), true),
            (Heard::State(Progress::Done), false),
            (Heard::State(Progress::NotStarted), false),
            (Heard::State(Progress::Refused), false),
            (Heard::State(Progress::Unknown), false),
        ] {
            let sent = Sent {
                work: work.clone(),
                kind: Work::DefenseAudit,
                answer,
            };
            assert_eq!(sent.open(), open, "{answer:?}");
        }
        Ok(())
    }

    #[test]
    fn only_an_unreadable_question_means_an_older_host() -> TestResult {
        let mut row = assignment(Some(defaults()), Timestamp::MAX);
        row.grant = granted(7, vec![Duty::Recommend]);
        let view = page(vec![row])?.view;
        let work = findings(&view, &[&incident("kept.rule", 7)])[0]
            .order(Work::Recommend, None)
            .ok_or("order")?;
        let protocol = SdkError::RemoteCall(RemoteCallErrorKind::Protocol);
        let ask = Call::Ask { work: work.clone() };
        assert!(unsupported(&protocol, &ask));
        for kind in [
            RemoteCallErrorKind::Transport,
            RemoteCallErrorKind::AuthorityRevoked,
            RemoteCallErrorKind::Busy,
        ] {
            assert!(!unsupported(&SdkError::RemoteCall(kind), &ask));
        }
        let review_until = Timestamp::from_second(5_060)?;
        for other in [
            Call::Inspect {},
            Call::Start {
                work,
                review: "ab".repeat(32),
                review_until,
            },
            Call::Apply {
                change: Change::Revoke {
                    id: "ab".repeat(32),
                    expected: 4,
                },
                review: "ab".repeat(32),
                review_until,
            },
        ] {
            assert!(!unsupported(&protocol, &other));
        }
        Ok(())
    }
}
