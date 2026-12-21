//! Closed, source-specific evidence. No arbitrary text, session ID, viewer
//! identity, diagnostic frame, peer address or timing trace enters a report.

use harw_protocol::{
    HostedState,
    endpoint::{DiagnosticResult, DiagnosticStage},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{HostError, Lesson, Result};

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
