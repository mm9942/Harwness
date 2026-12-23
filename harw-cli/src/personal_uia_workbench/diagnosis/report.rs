//! Closed, source-specific evidence. No arbitrary text, session ID, viewer
//! identity, diagnostic frame, peer address or timing trace enters a report.

use harw_protocol::{
    HostedState,
    endpoint::{
        ApprovalClass, BundleInspection, DiagnosticDomain, DiagnosticResult, DiagnosticStage,
        EndpointKind, MAX_PAGE_EVENTS, Observed, ProviderClass, WorkCounts,
    },
};
use harwness_sdk::{RecoveryProposal, RecoveryVerification, propose_recovery};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{HostError, Lesson, Result};
use crate::diagnose::{CaptureOutcome, Failure};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Age {
    NoMarker,
    UnderOneMinute,
    OverOneMinute,
}
impl Age {
    fn from(value: Option<u64>) -> Self {
        match value {
            None => Self::NoMarker,
            Some(ms) if ms < 60_000 => Self::UnderOneMinute,
            Some(_) => Self::OverOneMinute,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SessionState {
    Idle,
    Running,
    WaitingForApproval,
    WaitingForChild,
    Queued,
    Interrupted,
    Failed,
    Closed,
}

impl From<HostedState> for SessionState {
    fn from(value: HostedState) -> Self {
        match value {
            HostedState::Idle => Self::Idle,
            HostedState::Running => Self::Running,
            HostedState::WaitingForApproval => Self::WaitingForApproval,
            HostedState::WaitingForChild => Self::WaitingForChild,
            HostedState::Queued { .. } => Self::Queued,
            HostedState::Interrupted => Self::Interrupted,
            HostedState::Failed => Self::Failed,
            HostedState::Closed => Self::Closed,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "coverage", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Summary {
    Status {
        age: Age,
    },
    Session {
        state: SessionState,
        age: Age,
    },
    Page {
        last_returned_stage: Option<DiagnosticStage>,
        cursor: u64,
        gap: bool,
        dropped: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Observation {
    LimitedCoverage,
    ApprovalRequested,
    DependencyPending,
    SessionFailed,
    SessionEnded,
    ConnectionIssue,
    AccessWithdrawn,
    NoFaultEstablished,
}

impl Observation {
    fn guidance(self) -> (&'static str, &'static str) {
        match self {
            Self::LimitedCoverage => (
                "incomplete_observation_window",
                "check_current_source_and_missing_intervals",
            ),
            Self::ApprovalRequested => (
                "human_review_may_be_pending",
                "inspect_original_approval_without_answering",
            ),
            Self::DependencyPending => ("queued_or_waiting_for_child", "check_original_job_status"),
            Self::SessionFailed => (
                "cause_unconfirmed",
                "inspect_original_session_and_provider_state",
            ),
            Self::SessionEnded => (
                "planned_stop_or_interruption",
                "check_original_receipt_before_retry",
            ),
            Self::ConnectionIssue => (
                "connection_or_protocol_observation",
                "compare_current_attachment_and_server_status",
            ),
            Self::AccessWithdrawn => (
                "authorization_changed",
                "check_current_membership_and_grant",
            ),
            Self::NoFaultEstablished => (
                "progress_or_normal_waiting_possible",
                "ask_for_separate_current_observation_if_needed",
            ),
        }
    }

    pub(super) fn actionable(self) -> bool {
        self != Self::NoFaultEstablished
    }
}

impl Summary {
    pub(super) fn read(reply: DiagnosticResult) -> Result<Self> {
        match reply {
            DiagnosticResult::Status {
                last_event_age_ms, ..
            } => Ok(Self::Status {
                age: Age::from(last_event_age_ms),
            }),
            DiagnosticResult::Inspection {
                state,
                last_event_age_ms,
                ..
            } => Ok(Self::Session {
                state: state.into(),
                age: Age::from(last_event_age_ms),
            }),
            DiagnosticResult::Events {
                cursor,
                gap,
                dropped,
                events,
                remaining_secs: None,
            } => Ok(Self::Page {
                last_returned_stage: events.last().map(|event| event.stage),
                cursor,
                gap,
                dropped: dropped > 0,
            }),
            _ => Err(HostError::Revoked),
        }
    }

    pub(super) fn observation(self) -> Observation {
        use DiagnosticStage as D;
        use Observation::*;
        use SessionState as S;
        match self {
            Self::Page { gap: true, .. } | Self::Page { dropped: true, .. } => LimitedCoverage,
            Self::Session {
                state: S::WaitingForApproval,
                ..
            }
            | Self::Page {
                last_returned_stage: Some(D::WaitingForApproval),
                ..
            } => ApprovalRequested,
            Self::Session {
                state: S::WaitingForChild | S::Queued,
                ..
            }
            | Self::Page {
                last_returned_stage: Some(D::WaitingForChild | D::Queued),
                ..
            } => DependencyPending,
            Self::Session {
                state: S::Failed, ..
            }
            | Self::Page {
                last_returned_stage: Some(D::TurnFailed),
                ..
            } => SessionFailed,
            Self::Session {
                state: S::Interrupted | S::Closed,
                ..
            }
            | Self::Page {
                last_returned_stage: Some(D::TurnAborted | D::Cancelled),
                ..
            } => SessionEnded,
            Self::Page {
                last_returned_stage: Some(D::ConnectionError | D::ProtocolError | D::Disconnected),
                ..
            } => ConnectionIssue,
            Self::Page {
                last_returned_stage: Some(D::Revoked),
                ..
            } => AccessWithdrawn,
            _ => NoFaultEstablished,
        }
    }

    pub(super) fn project(self, previous: Option<(super::ContentDigest, Lesson)>) -> Value {
        let observation = self.observation();
        let (hypothesis, next) = observation.guidance();
        json!({
            "evidence":self, "observation":observation, "hypothesis":hypothesis,
            "alternative":"source_may_have_advanced_since_this_bounded_read",
            "next_read_only_check":next,"confidence":"observation_only",
            "previous_explicit_owner_assessment":previous.map(|(receipt,lesson)|json!({"receipt":receipt,"lesson":lesson})),
            "stalled":null,"recovery_verified":false,"approval_required_for_any_recovery":true,
            "automatic_retry":false,"session_changed":false,"provider_contacted":false,"capture_started":false,
        })
    }
}

/// What the assistant wants to find out. A closed name, never free text.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Symptom {
    NoAnswer,
    Slow,
    Disconnected,
    DisplayStuck,
    Other,
}

impl Symptom {
    pub(crate) const ALL: [Self; 5] = [
        Self::NoAnswer,
        Self::Slow,
        Self::Disconnected,
        Self::DisplayStuck,
        Self::Other,
    ];
}

/// Where an investigation was when a source failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Step {
    Connect,
    Session,
    Status,
    Progress,
    Capture,
}

/// One value of the source with a coarse age. Unknown is never false or zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "certainty", rename_all = "snake_case")]
enum Seen<T> {
    Known { value: T, age: Age },
    Partial { value: T, age: Age },
    Stale { value: T, age: Age },
    Unknown,
}

impl<T: Copy> Seen<T> {
    fn of<S>(observed: &Observed<S>, form: impl FnOnce(&S) -> T) -> Self {
        let age = |ms: &u64| Age::from(Some(*ms));
        match observed {
            Observed::Known { value, age_ms } => Self::Known {
                value: form(value),
                age: age(age_ms),
            },
            Observed::Partial { value, age_ms } => Self::Partial {
                value: form(value),
                age: age(age_ms),
            },
            Observed::Stale { value, age_ms } => Self::Stale {
                value: form(value),
                age: age(age_ms),
            },
            Observed::Unknown => Self::Unknown,
        }
    }

    /// Only this may support a finding.
    fn known(self) -> Option<T> {
        match self {
            Self::Known { value, .. } => Some(value),
            Self::Partial { .. } | Self::Stale { .. } | Self::Unknown => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Pending {
    NothingPending,
    Command,
    Patch,
    Tool,
    Question,
}

impl From<Option<ApprovalClass>> for Pending {
    fn from(value: Option<ApprovalClass>) -> Self {
        match value {
            None => Self::NothingPending,
            Some(ApprovalClass::Command) => Self::Command,
            Some(ApprovalClass::Patch) => Self::Patch,
            Some(ApprovalClass::Tool) => Self::Tool,
            Some(ApprovalClass::Question) => Self::Question,
        }
    }
}

/// Why a session waits, without its name and the times of its source.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
struct SessionView {
    last_event: Age,
    attached: Seen<bool>,
    state: Seen<SessionState>,
    stage: Seen<DiagnosticStage>,
    approval: Seen<Pending>,
    workers: Seen<WorkCounts>,
    jobs: Seen<WorkCounts>,
    provider_class: Seen<ProviderClass>,
    provider_stage: Seen<DiagnosticStage>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LastStep {
    NoneRecorded,
    Step(DiagnosticStage),
}

/// One page of steps. It starts with the oldest ones, so a full page does not
/// show the present.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
struct Page {
    last_step: LastStep,
    newer_steps_may_exist: bool,
    steps_missing: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Domain {
    Stream,
    Chat,
    Onion,
    Ui,
    Unknown,
}

/// One source under its number. Reads without an answer are null.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct SourceReport {
    source: usize,
    kind: EndpointKind,
    domain: Domain,
    answered: Vec<Step>,
    session: Option<SessionView>,
    last_event: Option<Age>,
    progress: Option<Page>,
    /// What the full inspection supports. It is shown once for all sources.
    #[serde(skip)]
    recovery: Option<RecoveryProposal>,
}

impl SourceReport {
    pub(super) fn new(source: usize, kind: EndpointKind) -> Self {
        Self {
            source,
            kind,
            domain: Domain::Unknown,
            answered: Vec::new(),
            session: None,
            last_event: None,
            progress: None,
            recovery: None,
        }
    }

    pub(super) fn describe(&mut self, domain: Option<DiagnosticDomain>) {
        self.domain = match domain {
            None => Domain::Unknown,
            Some(DiagnosticDomain::Stream) => Domain::Stream,
            Some(DiagnosticDomain::Chat) => Domain::Chat,
            Some(DiagnosticDomain::Onion) => Domain::Onion,
            Some(DiagnosticDomain::Ui) => Domain::Ui,
        };
    }

    /// False for an answer that belongs to no allowed read.
    pub(super) fn add(&mut self, reply: &DiagnosticResult) -> bool {
        let step = match reply {
            DiagnosticResult::Status {
                last_event_age_ms, ..
            } => {
                self.last_event = Some(Age::from(*last_event_age_ms));
                Step::Status
            }
            DiagnosticResult::Events {
                gap,
                dropped,
                events,
                ..
            } => {
                self.progress = Some(Page {
                    last_step: events
                        .last()
                        .map_or(LastStep::NoneRecorded, |event| LastStep::Step(event.stage)),
                    newer_steps_may_exist: events.len() >= MAX_PAGE_EVENTS,
                    steps_missing: *gap || *dropped > 0,
                });
                Step::Progress
            }
            DiagnosticResult::Inspection {
                state,
                last_event_age_ms,
                ..
            } => {
                self.session = Some(SessionView {
                    last_event: Age::from(*last_event_age_ms),
                    attached: Seen::Unknown,
                    // An older host states the state of this moment only.
                    state: Seen::Known {
                        value: state.clone().into(),
                        age: Age::UnderOneMinute,
                    },
                    stage: Seen::Unknown,
                    approval: Seen::Unknown,
                    workers: Seen::Unknown,
                    jobs: Seen::Unknown,
                    provider_class: Seen::Unknown,
                    provider_stage: Seen::Unknown,
                });
                Step::Session
            }
            DiagnosticResult::InspectionV2 {
                last_event_age_ms,
                inspect,
            } => {
                self.recovery = propose_recovery(inspect, *last_event_age_ms);
                let inspect = BundleInspection::from(&**inspect);
                self.session = Some(SessionView {
                    last_event: Age::from(*last_event_age_ms),
                    attached: Seen::of(&inspect.attached, |value| *value),
                    state: Seen::of(&inspect.state, |value| value.clone().into()),
                    stage: Seen::of(&inspect.stage, |value| *value),
                    approval: Seen::of(&inspect.approval, |value| (*value).into()),
                    workers: Seen::of(&inspect.workers, |value| *value),
                    jobs: Seen::of(&inspect.jobs, |value| *value),
                    provider_class: Seen::of(&inspect.provider_class, |value| *value),
                    provider_stage: Seen::of(&inspect.provider_stage, |value| *value),
                });
                Step::Session
            }
            _ => return false,
        };
        self.answered.push(step);
        true
    }

    /// What this source states about itself, with the rules of `inspect`.
    fn observations(&self) -> Vec<Observation> {
        let mut found = Vec::new();
        if let Some(session) = &self.session {
            if session
                .approval
                .known()
                .is_some_and(|pending| pending != Pending::NothingPending)
            {
                found.push(Observation::ApprovalRequested);
            }
            if let Some(state) = session.state.known() {
                let age = session.last_event;
                found.push(Summary::Session { state, age }.observation());
            }
        }
        if let Some(page) = &self.progress {
            let last_returned_stage = match page.last_step {
                LastStep::NoneRecorded => None,
                LastStep::Step(stage) => Some(stage),
            };
            let summary = Summary::Page {
                last_returned_stage,
                cursor: 0,
                gap: page.steps_missing || page.newer_steps_may_exist,
                dropped: false,
            };
            found.push(summary.observation());
        }
        let mut distinct = Vec::new();
        for observation in found {
            if observation.actionable() && !distinct.contains(&observation) {
                distinct.push(observation);
            }
        }
        distinct
    }

    /// The session works, and its last event is recent.
    fn progressing(&self) -> bool {
        self.session.is_some_and(|session| {
            session.state.known() == Some(SessionState::Running)
                && session.last_event == Age::UnderOneMinute
        })
    }
}

/// A source without an answer, and why.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(super) struct Failed {
    pub(super) source: usize,
    pub(super) step: Step,
    pub(super) failure: Failure,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SameChat {
    Yes,
    No,
    Unknown,
}

/// What the measured values state. It names a place and never a cause.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "finding", rename_all = "snake_case")]
pub(super) enum Fact {
    Observed {
        source: usize,
        observation: Observation,
    },
    /// The server works, and the last event of the phone is older.
    ServerProgressesPhoneShowsNothingNewer { server: usize, phone: usize },
    /// The result of a recording on both sides.
    Compared {
        stuck_at: &'static str,
        same_chat: SameChat,
    },
    /// The last step of a recording on one side.
    Recorded {
        source: usize,
        last_step: LastStep,
        steps_missing: bool,
    },
    NoFaultEstablished,
    NothingAnswered,
}

/// The measured part of a recording, for sources given by their numbers.
pub(super) fn recorded(outcome: &CaptureOutcome, number: impl Fn(usize) -> usize) -> Vec<Fact> {
    let compared = outcome
        .comparison
        .map(|(finding, same_chat)| Fact::Compared {
            stuck_at: finding.name(),
            same_chat: match same_chat {
                Some(true) => SameChat::Yes,
                Some(false) => SameChat::No,
                None => SameChat::Unknown,
            },
        });
    let steps = outcome.steps.map(|steps| Fact::Recorded {
        source: number(steps.source),
        last_step: steps
            .latest
            .map_or(LastStep::NoneRecorded, LastStep::Step),
        steps_missing: steps.incomplete,
    });
    compared.into_iter().chain(steps).collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Cause {
    WaitsForOwnerApproval,
    WaitsForOtherWork,
    WaitsForInputOrHasFinished,
    SessionFailed,
    ConnectionInterrupted,
    PhoneDisplayStalled,
    PhoneShowsAnotherChat,
    ServerWorkStalled,
    AccessChanged,
    PhoneNotReachable,
    ServerNotReachable,
    NotEstablished,
}

/// The causes that a notice to the owner can name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AlertCause {
    Approval,
    Work,
    Connection,
    Display,
    Unreachable,
}

impl AlertCause {
    fn of(cause: Cause) -> Option<Self> {
        match cause {
            Cause::WaitsForOwnerApproval => Some(Self::Approval),
            Cause::WaitsForOtherWork => Some(Self::Work),
            Cause::ConnectionInterrupted => Some(Self::Connection),
            Cause::PhoneDisplayStalled => Some(Self::Display),
            Cause::PhoneNotReachable | Cause::ServerNotReachable => Some(Self::Unreachable),
            Cause::WaitsForInputOrHasFinished
            | Cause::SessionFailed
            | Cause::PhoneShowsAnotherChat
            | Cause::ServerWorkStalled
            | Cause::AccessChanged
            | Cause::NotEstablished => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Certainty {
    /// A finding states exactly this.
    Supported,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
struct Hypothesis {
    cause: Cause,
    certainty: Certainty,
}

/// The next step. None of them is taken automatically.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum NextCheck {
    OwnerReviewsPendingApproval,
    OwnerSharesSourceAgain,
    OwnerUpdatesOtherSide,
    OwnerOpensAppOnPhone,
    OwnerReviewsSessionError,
    CheckWaitingWork,
    RepeatLater,
    OwnerMayApproveOneRecording,
    ObserveAgainIfItContinues,
}

/// Everything the assistant and its model learn. It names no host, device,
/// session, approval or grant and holds no error text. The assistant can only
/// name the proposed way to help. It never carries it out.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Investigation {
    symptom: Symptom,
    sources: Vec<SourceReport>,
    findings: Vec<Fact>,
    failures: Vec<Failed>,
    hypotheses: Vec<Hypothesis>,
    next_check: NextCheck,
    recovery: Option<RecoveryProposal>,
}

impl Investigation {
    pub(super) fn new(
        symptom: Symptom,
        sources: Vec<SourceReport>,
        failures: Vec<Failed>,
        recorded: Vec<Fact>,
    ) -> Self {
        let findings = findings(&sources, recorded);
        let hypotheses = hypotheses(&sources, &findings, &failures);
        let next_check = next_check(&sources, &findings, &failures);
        let recovery = sources.iter().find_map(|source| source.recovery);
        Self {
            symptom,
            sources,
            findings,
            failures,
            hypotheses,
            next_check,
            recovery,
        }
    }

    /// Sources with at least one answer.
    pub(super) fn answered(&self) -> usize {
        self.sources
            .iter()
            .filter(|source| !source.answered.is_empty())
            .count()
    }

    pub(super) fn failures(&self) -> usize {
        self.failures.len()
    }

    pub(super) fn recovery(&self) -> Option<RecoveryProposal> {
        self.recovery
    }

    /// Whether a server says that the session works right now.
    pub(super) fn progresses(&self) -> bool {
        self.sources.iter().any(SourceReport::progressing)
    }

    /// The causes for a notice, each once. True only if a finding states
    /// exactly this. Any other one is a guess.
    pub(super) fn causes(&self) -> Vec<(AlertCause, bool)> {
        let mut causes: Vec<(AlertCause, bool)> = Vec::new();
        for row in &self.hypotheses {
            let Some(cause) = AlertCause::of(row.cause) else {
                continue;
            };
            let confirmed = row.certainty == Certainty::Supported;
            match causes.iter_mut().find(|(other, _)| *other == cause) {
                Some((_, known)) => *known |= confirmed,
                None => causes.push((cause, confirmed)),
            }
        }
        causes
    }
}

/// What became of one proposal. The owner carries it out elsewhere, and that
/// operation keeps its own receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RecoveryReceipt {
    pub(super) proposal: RecoveryProposal,
    pub(super) verification: RecoveryVerification,
    pub(super) checked_at: Timestamp,
}

fn findings(sources: &[SourceReport], recorded: Vec<Fact>) -> Vec<Fact> {
    let mut found = Vec::new();
    for source in sources {
        for observation in source.observations() {
            found.push(Fact::Observed {
                source: source.source,
                observation,
            });
        }
    }
    let phones = || {
        sources
            .iter()
            .filter(|row| row.kind == EndpointKind::Android)
    };
    for server in sources.iter().filter(|source| source.progressing()) {
        for phone in phones().filter(|phone| phone.last_event == Some(Age::OverOneMinute)) {
            found.push(Fact::ServerProgressesPhoneShowsNothingNewer {
                server: server.source,
                phone: phone.source,
            });
        }
    }
    found.extend(recorded);
    if found.is_empty() {
        let answered = sources.iter().any(|source| !source.answered.is_empty());
        found.push(if answered {
            Fact::NoFaultEstablished
        } else {
            Fact::NothingAnswered
        });
    }
    found
}

fn unreachable(failure: Failure) -> bool {
    matches!(
        failure,
        Failure::Offline
            | Failure::Asleep
            | Failure::Starting
            | Failure::NotConnected
            | Failure::Lost
            | Failure::TimedOut
    )
}

/// The kind of the source that a failure names.
fn kind_of(sources: &[SourceReport], failed: &Failed) -> Option<EndpointKind> {
    sources
        .iter()
        .find(|source| source.source == failed.source)
        .map(|source| source.kind)
}

fn hypotheses(sources: &[SourceReport], facts: &[Fact], failures: &[Failed]) -> Vec<Hypothesis> {
    use Certainty::{Supported, Unconfirmed};
    let mut causes = Vec::new();
    for fact in facts {
        match fact {
            Fact::Observed { observation, .. } => match observation {
                Observation::ApprovalRequested => {
                    causes.push((Cause::WaitsForOwnerApproval, Supported));
                }
                Observation::DependencyPending => {
                    causes.push((Cause::WaitsForOtherWork, Supported));
                }
                // The state names no reason, and an event can be over.
                Observation::SessionFailed => causes.push((Cause::SessionFailed, Unconfirmed)),
                Observation::ConnectionIssue => {
                    causes.push((Cause::ConnectionInterrupted, Unconfirmed));
                }
                Observation::AccessWithdrawn => causes.push((Cause::AccessChanged, Unconfirmed)),
                Observation::SessionEnded
                | Observation::LimitedCoverage
                | Observation::NoFaultEstablished => {}
            },
            Fact::ServerProgressesPhoneShowsNothingNewer { .. } => {
                causes.push((Cause::PhoneDisplayStalled, Unconfirmed));
                causes.push((Cause::ConnectionInterrupted, Unconfirmed));
            }
            Fact::Compared { stuck_at, .. } => match *stuck_at {
                "phone" => causes.push((Cause::PhoneDisplayStalled, Supported)),
                "connection" => causes.push((Cause::ConnectionInterrupted, Supported)),
                // Silence is no proof that the work stands still.
                "server" => causes.push((Cause::ServerWorkStalled, Unconfirmed)),
                "waiting" => causes.push((Cause::WaitsForInputOrHasFinished, Supported)),
                "other_chat" => causes.push((Cause::PhoneShowsAnotherChat, Supported)),
                _ => {}
            },
            Fact::Recorded { .. } | Fact::NoFaultEstablished | Fact::NothingAnswered => {}
        }
    }
    for failed in failures.iter().filter(|row| unreachable(row.failure)) {
        match kind_of(sources, failed) {
            Some(EndpointKind::Android) => causes.push((Cause::PhoneNotReachable, Unconfirmed)),
            Some(EndpointKind::Server) => causes.push((Cause::ServerNotReachable, Unconfirmed)),
            None => {}
        }
    }
    let mut rows: Vec<Hypothesis> = Vec::new();
    for (cause, certainty) in causes {
        match rows.iter_mut().find(|row| row.cause == cause) {
            Some(row) if certainty == Supported => row.certainty = Supported,
            Some(_) => {}
            None => rows.push(Hypothesis { cause, certainty }),
        }
    }
    if rows.is_empty() {
        rows.push(Hypothesis {
            cause: Cause::NotEstablished,
            certainty: Unconfirmed,
        });
    }
    rows
}

fn next_check(sources: &[SourceReport], facts: &[Fact], failures: &[Failed]) -> NextCheck {
    let observed = |wanted: Observation| {
        facts.iter().any(
            |fact| matches!(fact, Fact::Observed { observation, .. } if *observation == wanted),
        )
    };
    let failed = |wanted: &[Failure]| failures.iter().any(|row| wanted.contains(&row.failure));
    let phone_away = failures.iter().any(|row| {
        kind_of(sources, row) == Some(EndpointKind::Android)
            && matches!(
                row.failure,
                Failure::Offline | Failure::Asleep | Failure::Starting | Failure::NotConnected
            )
    });
    let both = [EndpointKind::Android, EndpointKind::Server]
        .iter()
        .all(|kind| {
            sources
                .iter()
                .any(|source| source.kind == *kind && !source.answered.is_empty())
        });
    let measured = facts
        .iter()
        .any(|fact| matches!(fact, Fact::Compared { .. } | Fact::Recorded { .. }));
    if observed(Observation::ApprovalRequested) {
        NextCheck::OwnerReviewsPendingApproval
    } else if observed(Observation::SessionFailed) {
        NextCheck::OwnerReviewsSessionError
    } else if observed(Observation::DependencyPending) {
        NextCheck::CheckWaitingWork
    } else if phone_away {
        NextCheck::OwnerOpensAppOnPhone
    } else if failed(&[Failure::NotShared, Failure::Refused]) {
        NextCheck::OwnerSharesSourceAgain
    } else if failed(&[Failure::Unsupported]) {
        NextCheck::OwnerUpdatesOtherSide
    } else if !failures.is_empty() {
        NextCheck::RepeatLater
    } else if both && !measured {
        NextCheck::OwnerMayApproveOneRecording
    } else {
        NextCheck::ObserveAgainIfItContinues
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::endpoint::{DiagnosticEvent, PendingApproval, SessionInspect, SessionOwner};
    use harw_types::{ApprovalId, SessionId};
    use harwness_sdk::Finding;

    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn known<T>(value: T) -> Observed<T> {
        Observed::Known { value, age_ms: 1234 }
    }

    fn inspection(state: Observed<HostedState>) -> TestResult<SessionInspect> {
        Ok(SessionInspect {
            session: SessionId::try_from_str("private-session")?,
            owner: SessionOwner::Server,
            observed_at: 1_700_000_000_123,
            attached: Observed::Unknown,
            state,
            stage: Observed::Unknown,
            approval: Observed::Unknown,
            workers: Observed::Unknown,
            jobs: Observed::Unknown,
            provider_class: Observed::Unknown,
            provider_stage: Observed::Unknown,
        })
    }

    fn server(inspect: SessionInspect) -> SourceReport {
        let mut source = SourceReport::new(0, EndpointKind::Server);
        source.describe(Some(DiagnosticDomain::Chat));
        assert!(source.add(&DiagnosticResult::InspectionV2 {
            last_event_age_ms: Some(1234),
            inspect: Box::new(inspect),
        }));
        source
    }

    fn phone(last_event_age_ms: Option<u64>) -> SourceReport {
        let mut source = SourceReport::new(1, EndpointKind::Android);
        source.describe(Some(DiagnosticDomain::Ui));
        assert!(source.add(&DiagnosticResult::Status {
            last_event_age_ms,
            active_captures: 0,
            subscriptions: 0,
        }));
        source
    }

    #[test]
    fn an_offline_phone_is_a_finding_and_unknown_stays_unknown() -> TestResult {
        let result = Investigation::new(
            Symptom::NoAnswer,
            vec![
                server(inspection(known(HostedState::Running))?),
                SourceReport::new(1, EndpointKind::Android),
            ],
            vec![Failed {
                source: 1,
                step: Step::Connect,
                failure: Failure::Offline,
            }],
            Vec::new(),
        );
        assert_eq!((result.answered(), result.failures()), (1, 1));
        let view = serde_json::to_value(&result)?;
        assert_eq!(
            view["failures"],
            json!([{"source": 1, "step": "connect", "failure": "offline"}])
        );
        assert_eq!(
            view["hypotheses"],
            json!([{"cause": "phone_not_reachable", "certainty": "unconfirmed"}])
        );
        assert_eq!(view["next_check"], "owner_opens_app_on_phone");
        let session = &view["sources"][0]["session"];
        assert_eq!(session["state"]["value"], "running");
        for field in ["attached", "approval", "workers", "jobs", "provider_class"] {
            assert_eq!(session[field], json!({"certainty": "unknown"}), "{field}");
        }
        assert_eq!(view["sources"][1]["domain"], "unknown");
        assert!(view["sources"][1]["last_event"].is_null());
        Ok(())
    }

    #[test]
    fn no_identifier_or_exact_time_reaches_the_report() -> TestResult {
        let mut inspect = inspection(known(HostedState::WaitingForApproval))?;
        inspect.approval = known(Some(PendingApproval {
            id: ApprovalId::try_from_str("private-approval")?,
            kind: ApprovalClass::Command,
        }));
        let result = Investigation::new(
            Symptom::Slow,
            vec![server(inspect), phone(Some(98_765))],
            Vec::new(),
            Vec::new(),
        );
        let text = serde_json::to_string(&result)?;
        for secret in ["private", "1700000000123", "1234", "98765"] {
            assert!(!text.contains(secret), "{secret}");
        }
        let view = serde_json::to_value(&result)?;
        assert_eq!(
            view["findings"],
            json!([{"finding": "observed", "source": 0, "observation": "approval_requested"}])
        );
        assert_eq!(
            view["hypotheses"],
            json!([{"cause": "waits_for_owner_approval", "certainty": "supported"}])
        );
        assert_eq!(view["next_check"], "owner_reviews_pending_approval");
        Ok(())
    }

    #[test]
    fn two_sides_support_a_place_only_after_a_recording() -> TestResult {
        let sources = || {
            Ok::<_, Box<dyn std::error::Error>>(vec![
                server(inspection(known(HostedState::Running))?),
                phone(Some(120_000)),
            ])
        };
        let plain = Investigation::new(Symptom::DisplayStuck, sources()?, Vec::new(), Vec::new());
        assert_eq!(
            plain.findings,
            [Fact::ServerProgressesPhoneShowsNothingNewer {
                server: 0,
                phone: 1
            }]
        );
        assert!(
            plain
                .hypotheses
                .iter()
                .all(|row| row.certainty == Certainty::Unconfirmed)
        );
        assert_eq!(plain.next_check, NextCheck::OwnerMayApproveOneRecording);

        let outcome = CaptureOutcome {
            comparison: Some((Finding::Phone, None)),
            ..CaptureOutcome::default()
        };
        let facts = recorded(&outcome, |place| place);
        assert_eq!(
            serde_json::to_value(&facts)?,
            json!([{"finding": "compared", "stuck_at": "phone", "same_chat": "unknown"}])
        );
        let measured = Investigation::new(Symptom::DisplayStuck, sources()?, Vec::new(), facts);
        assert!(measured.hypotheses.contains(&Hypothesis {
            cause: Cause::PhoneDisplayStalled,
            certainty: Certainty::Supported,
        }));
        // An older state supports nothing.
        let stale = server(inspection(Observed::Stale {
            value: HostedState::Failed,
            age_ms: 5,
        })?);
        let result = Investigation::new(Symptom::Other, vec![stale], Vec::new(), Vec::new());
        assert_eq!(result.findings, [Fact::NoFaultEstablished]);
        let silent = SourceReport::new(0, EndpointKind::Server);
        let result = Investigation::new(Symptom::Other, vec![silent], Vec::new(), Vec::new());
        assert_eq!(result.findings, [Fact::NothingAnswered]);
        Ok(())
    }

    #[test]
    fn a_proposal_is_a_closed_name_and_a_guess_stays_a_guess() -> TestResult {
        let mut still = SourceReport::new(0, EndpointKind::Server);
        assert!(still.add(&DiagnosticResult::InspectionV2 {
            last_event_age_ms: Some(987_654),
            inspect: Box::new(inspection(known(HostedState::Running))?),
        }));
        let away = SourceReport::new(1, EndpointKind::Android);
        let offline = Failed {
            source: 1,
            step: Step::Connect,
            failure: Failure::Offline,
        };
        let result = Investigation::new(
            Symptom::NoAnswer,
            vec![still, away],
            vec![offline],
            Vec::new(),
        );
        assert!(!result.progresses());
        assert_eq!(result.causes(), [(AlertCause::Unreachable, false)]);
        let view = serde_json::to_value(&result)?;
        assert_eq!(
            view["recovery"],
            json!({
                "action": "interrupt_turn", "target": "turn", "impact": "turn_ends",
                "reversible": false, "approval": "owner_stops_turn",
            })
        );
        assert!(view["sources"][0].get("recovery").is_none());
        assert!(!view.to_string().contains("987654"));

        let working = Investigation::new(
            Symptom::NoAnswer,
            vec![server(inspection(known(HostedState::Running))?)],
            Vec::new(),
            Vec::new(),
        );
        assert!(working.progresses() && working.causes().is_empty());
        assert_eq!(working.recovery(), None);
        let waiting = Investigation::new(
            Symptom::NoAnswer,
            vec![server(inspection(known(HostedState::WaitingForApproval))?)],
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(waiting.causes(), [(AlertCause::Approval, true)]);
        Ok(())
    }

    #[test]
    fn a_full_page_of_old_steps_is_not_the_present() {
        let events = |count: u64| DiagnosticResult::Events {
            cursor: count,
            dropped: 0,
            gap: false,
            remaining_secs: None,
            events: (1..=count)
                .map(|sequence| DiagnosticEvent {
                    sequence,
                    elapsed_ms: sequence,
                    stage: DiagnosticStage::TurnFailed,
                })
                .collect(),
        };
        for (count, observation) in [
            (3, Observation::SessionFailed),
            (MAX_PAGE_EVENTS as u64, Observation::LimitedCoverage),
        ] {
            let mut source = SourceReport::new(0, EndpointKind::Server);
            assert!(source.add(&events(count)));
            assert_eq!(source.observations(), [observation]);
        }
        let mut source = SourceReport::new(0, EndpointKind::Server);
        assert!(!source.add(&DiagnosticResult::Busy) && source.answered.is_empty());
    }
}
