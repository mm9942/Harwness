//! Closed, redacted observations over a separately negotiated Client Onion
//! visit. A verified viewer and a scoped grant are both necessary. There is
//! no text, provider argument, proxy, session mutation or log export method.
pub mod context;

use harw_types::{DeviceId, NodeId, SessionId, TenantId};
use serde::{Deserialize, Serialize};

use crate::HostedState;

pub const FEATURE: &str = "endpoint.diagnostics.v1";
pub const METHOD: &str = "endpoint.exchange";
pub const MAX_PAGE_EVENTS: usize = 24;
pub const MAX_ENDPOINTS: usize = 12;
pub const MAX_LEASE_SECS: u16 = 600;
pub const INVITATION_SECS: u64 = 120;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticViewer {
    pub tenant: TenantId,
    pub device: DeviceId,
    pub node: NodeId,
    pub key_fingerprint: [u8; 32],
    pub membership_revision: u64,
}

fn visible_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.trim() == value
        && !value.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

impl DiagnosticViewer {
    #[must_use]
    pub fn valid(&self) -> bool {
        visible_identifier(self.tenant.as_str())
            && visible_identifier(self.device.as_str())
            && visible_identifier(self.node.as_str())
            && self.key_fingerprint != [0; 32]
            && self.membership_revision != 0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointRef {
    pub node: NodeId,
    pub runtime_epoch: u64,
    pub grant_revision: u64,
    pub route_epoch: u64,
}

impl EndpointRef {
    #[must_use]
    pub fn valid(&self) -> bool {
        visible_identifier(self.node.as_str())
            && self.runtime_epoch != 0
            && self.grant_revision != 0
            && self.route_epoch != 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointKind {
    Android,
    Server,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticDomain {
    Stream,
    Chat,
    Onion,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointDescriptor {
    pub target: EndpointRef,
    pub kind: EndpointKind,
    pub domain: DiagnosticDomain,
    pub allow_capture: bool,
    pub remaining_secs: u16,
}

impl EndpointDescriptor {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.target.valid() && valid_duration(self.remaining_secs)
    }

    #[must_use]
    pub fn allows(&self, operation: &DiagnosticOperation) -> bool {
        self.valid()
            && operation.valid()
            && match operation {
                DiagnosticOperation::StartCapture { duration_secs, .. } => {
                    self.allow_capture && *duration_secs <= self.remaining_secs
                }
                DiagnosticOperation::StopCapture { .. }
                | DiagnosticOperation::CaptureStatus { .. } => self.allow_capture,
                DiagnosticOperation::Subscribe { duration_secs, .. } => {
                    *duration_secs <= self.remaining_secs
                }
                DiagnosticOperation::Inspect { .. } => self.kind == EndpointKind::Server,
                _ => true,
            }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum DiagnosticOperation {
    Status,
    Snapshot {
        after: u64,
    },
    Subscribe {
        id: u64,
        after: u64,
        duration_secs: u16,
    },
    Next {
        id: u64,
        after: u64,
    },
    Unsubscribe {
        id: u64,
    },
    StartCapture {
        id: u64,
        duration_secs: u16,
    },
    StopCapture {
        id: u64,
    },
    CaptureStatus {
        id: u64,
    },
    Inspect {
        session: SessionId,
    },
}

fn valid_duration(seconds: u16) -> bool {
    (1..=MAX_LEASE_SECS).contains(&seconds)
}

impl DiagnosticOperation {
    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::Status | Self::Snapshot { .. } => true,
            Self::Inspect { session } => visible_identifier(session.as_str()),
            Self::Subscribe {
                id, duration_secs, ..
            }
            | Self::StartCapture { id, duration_secs } => {
                *id != 0 && valid_duration(*duration_secs)
            }
            Self::Next { id, .. }
            | Self::Unsubscribe { id }
            | Self::CaptureStatus { id }
            | Self::StopCapture { id } => *id != 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticStage {
    Attached,
    Detached,
    TurnStarted,
    TurnCompleted,
    TurnAborted,
    TurnFailed,
    AnswerProgress,
    ReasoningProgress,
    Reattach,
    Refresh,
    EndOfStream,
    ConnectionError,
    ProtocolError,
    Revoked,
    Connecting,
    Connected,
    Cancelled,
    Disconnected,
    WaitingForApproval,
    WaitingForChild,
    Queued,
    Idle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticEvent {
    /// Scoped to one authorized source domain and runtime epoch.
    pub sequence: u64,
    /// Relative to the local observation origin. Not a wall clock.
    pub elapsed_ms: u64,
    pub stage: DiagnosticStage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureState {
    Active,
    Stopped,
    Expired,
    Exhausted,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum DiagnosticResult {
    Status {
        last_event_age_ms: Option<u64>,
        active_captures: u8,
        subscriptions: u8,
    },
    Events {
        cursor: u64,
        dropped: u64,
        gap: bool,
        remaining_secs: Option<u16>,
        events: Vec<DiagnosticEvent>,
    },
    Unsubscribed {
        id: u64,
    },
    Capture {
        id: u64,
        remaining_secs: u16,
        state: CaptureState,
    },
    Inspection {
        session: SessionId,
        state: HostedState,
        last_event_age_ms: Option<u64>,
    },
    Unavailable,
    Conflict,
    Busy,
}

impl DiagnosticResult {
    #[must_use]
    pub fn valid_for(&self, operation: &DiagnosticOperation) -> bool {
        use DiagnosticOperation as Op;
        if !operation.valid() {
            return false;
        }
        match (self, operation) {
            (Self::Unavailable | Self::Conflict | Self::Busy, _)
            | (Self::Status { .. }, Op::Status) => true,
            (Self::Inspection { session, .. }, Op::Inspect { session: expected }) => {
                session == expected
            }
            (Self::Unsubscribed { id }, Op::Unsubscribe { id: expected }) => id == expected,
            (
                Self::Capture {
                    id,
                    state,
                    remaining_secs,
                },
                Op::StartCapture { id: expected, .. }
                | Op::StopCapture { id: expected }
                | Op::CaptureStatus { id: expected },
            ) => {
                id == expected
                    && match state {
                        CaptureState::Active => {
                            valid_duration(*remaining_secs)
                                && !matches!(operation, Op::StopCapture { .. })
                        }
                        _ => *remaining_secs == 0,
                    }
            }
            (
                Self::Events {
                    cursor,
                    gap,
                    remaining_secs,
                    events,
                    ..
                },
                Op::Snapshot { after } | Op::Subscribe { after, .. } | Op::Next { after, .. },
            ) => {
                events.len() <= MAX_PAGE_EVENTS
                    && match operation {
                        Op::Snapshot { .. } => remaining_secs.is_none(),
                        _ => remaining_secs.is_some_and(valid_duration),
                    }
                    && (*gap || *cursor >= *after)
                    && events
                        .first()
                        .is_none_or(|first| first.sequence > *after && first.sequence > 0)
                    && events.windows(2).all(|pair| {
                        pair[0].sequence < pair[1].sequence
                            && pair[0].elapsed_ms <= pair[1].elapsed_ms
                    })
                    && events.last().is_none_or(|last| last.sequence == *cursor)
            }
            _ => false,
        }
    }
}

/// One answer to one previously issued, bounded reverse request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointDelivery {
    pub sequence: u64,
    pub result: DiagnosticResult,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case", deny_unknown_fields)]
pub enum EndpointRequest {
    Discover,
    /// A short, one-use invitation to review an exact, enrolled viewer. It
    /// does not grant observation. Both parties must already authenticate.
    Invite {
        code: u64,
    },
    Review {
        code: u64,
    },
    Offer {
        code: u64,
        viewer: DiagnosticViewer,
        runtime_epoch: u64,
        grant_revision: u64,
        domain: DiagnosticDomain,
        allow_capture: bool,
        duration_secs: u16,
    },
    Poll {
        target: EndpointRef,
        completed: Option<EndpointDelivery>,
    },
    Query {
        target: EndpointRef,
        operation: DiagnosticOperation,
    },
}

#[must_use]
pub fn valid_code(code: u64) -> bool {
    (1_000_000_000_000_000..10_000_000_000_000_000).contains(&code)
}

impl EndpointRequest {
    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::Discover => true,
            Self::Invite { code } | Self::Review { code } => valid_code(*code),
            Self::Offer {
                code,
                viewer,
                runtime_epoch,
                grant_revision,
                duration_secs,
                ..
            } => {
                valid_code(*code)
                    && viewer.valid()
                    && *runtime_epoch != 0
                    && *grant_revision != 0
                    && valid_duration(*duration_secs)
            }
            Self::Poll { target, completed } => {
                target.valid() && completed.as_ref().is_none_or(|d| d.sequence != 0)
            }
            Self::Query { target, operation } => target.valid() && operation.valid(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "response", rename_all = "snake_case", deny_unknown_fields)]
pub enum EndpointResponse {
    Directory {
        viewer: DiagnosticViewer,
        endpoints: Vec<EndpointDescriptor>,
    },
    Invited,
    Review {
        viewer: DiagnosticViewer,
    },
    Offered {
        endpoint: EndpointDescriptor,
    },
    Idle {
        target: EndpointRef,
    },
    Command {
        target: EndpointRef,
        viewer: DiagnosticViewer,
        sequence: u64,
        operation: DiagnosticOperation,
    },
    Result {
        target: EndpointRef,
        result: DiagnosticResult,
    },
}

impl EndpointResponse {
    #[must_use]
    pub fn valid_for(&self, request: &EndpointRequest) -> bool {
        use EndpointRequest as Req;
        if !request.valid() {
            return false;
        }
        match (self, request) {
            (Self::Directory { viewer, endpoints }, Req::Discover) => {
                viewer.valid()
                    && endpoints.len() <= MAX_ENDPOINTS
                    && endpoints.iter().enumerate().all(|(index, endpoint)| {
                        endpoint.valid()
                            && !endpoints[..index]
                                .iter()
                                .any(|other| other.target == endpoint.target)
                    })
            }
            (Self::Invited, Req::Invite { .. }) => true,
            (Self::Review { viewer }, Req::Review { .. }) => viewer.valid(),
            (
                Self::Offered { endpoint },
                Req::Offer {
                    runtime_epoch,
                    grant_revision,
                    domain,
                    allow_capture,
                    duration_secs,
                    ..
                },
            ) => {
                endpoint.valid()
                    && endpoint.kind == EndpointKind::Android
                    && endpoint.target.runtime_epoch == *runtime_epoch
                    && endpoint.target.grant_revision == *grant_revision
                    && endpoint.domain == *domain
                    && endpoint.allow_capture == *allow_capture
                    && endpoint.remaining_secs <= *duration_secs
            }
            (Self::Idle { target }, Req::Poll { target: exact, .. }) => target == exact,
            (
                Self::Command {
                    target,
                    viewer,
                    sequence,
                    operation,
                },
                Req::Poll { target: exact, .. },
            ) => {
                target == exact
                    && viewer.valid()
                    && *sequence != 0
                    && operation.valid()
                    && !matches!(operation, DiagnosticOperation::Inspect { .. })
            }
            (
                Self::Result { target, result },
                Req::Query {
                    target: exact,
                    operation,
                },
            ) => target == exact && result.valid_for(operation),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::ClientChannel;

    #[test]
    fn exact_negotiation_bounds_and_no_free_form_payloads() {
        assert!(ClientChannel::Endpoint.session_method_allowed(METHOD));
        assert!(!ClientChannel::Assistant.session_method_allowed(METHOD));
        assert!(
            !ClientChannel::Endpoint
                .session_method_allowed(crate::methods::METHOD_ASSISTANT_PRESENTATION)
        );
        assert_eq!(
            ClientChannel::from_session_path("/harw/endpoint/v1"),
            Some(ClientChannel::Endpoint)
        );
        for other in [
            ClientChannel::Session,
            ClientChannel::Files,
            ClientChannel::Dod,
        ] {
            assert!(!other.session_method_allowed(METHOD));
        }
        for code in [0, 999_999_999_999_999, 10_000_000_000_000_000, u64::MAX] {
            assert!(!valid_code(code));
        }
        assert!(valid_code(1_000_000_000_000_000));
        assert!(
            !DiagnosticOperation::StartCapture {
                id: 1,
                duration_secs: 601
            }
            .valid()
        );
        assert!(
            !DiagnosticOperation::Subscribe {
                id: 0,
                after: 0,
                duration_secs: 20
            }
            .valid()
        );
        assert!(
            serde_json::from_str::<DiagnosticOperation>(r#"{"op":"status","text":"private"}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<DiagnosticEvent>(
                r#"{"sequence":1,"elapsed_ms":1,"stage":"raw_log"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<DiagnosticEvent>(
                r#"{"sequence":1,"elapsed_ms":1,"stage":"attached","token":"redacted"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn query_rejects_replaced_target_cursor_or_capture() -> Result<(), Box<dyn std::error::Error>> {
        let target = EndpointRef {
            node: NodeId::try_from_str("device")?,
            runtime_epoch: 3,
            grant_revision: 4,
            route_epoch: 5,
        };
        let operation = DiagnosticOperation::Snapshot { after: 20 };
        let request = EndpointRequest::Query {
            target: target.clone(),
            operation: operation.clone(),
        };
        let event = DiagnosticEvent {
            sequence: 21,
            elapsed_ms: 12,
            stage: DiagnosticStage::Connected,
        };
        let page = |events| DiagnosticResult::Events {
            cursor: 21,
            dropped: 0,
            gap: false,
            remaining_secs: None,
            events,
        };
        assert!(page(vec![event]).valid_for(&operation));
        assert!(!page(vec![event, event]).valid_for(&operation));
        assert!(!page(vec![event; MAX_PAGE_EVENTS + 1]).valid_for(&operation));
        let reply = EndpointResponse::Result {
            target: target.clone(),
            result: page(vec![event]),
        };
        assert!(reply.valid_for(&request));
        for updated in [
            EndpointRef {
                grant_revision: 5,
                ..target.clone()
            },
            EndpointRef {
                runtime_epoch: 4,
                ..target.clone()
            },
            EndpointRef {
                route_epoch: 6,
                ..target.clone()
            },
        ] {
            assert!(!reply.valid_for(&EndpointRequest::Query {
                target: updated,
                operation: operation.clone()
            }));
        }
        let receipt = DiagnosticResult::Capture {
            id: 1,
            state: CaptureState::Active,
            remaining_secs: 40,
        };
        assert!(receipt.valid_for(&DiagnosticOperation::CaptureStatus { id: 1 }));
        assert!(!receipt.valid_for(&DiagnosticOperation::CaptureStatus { id: 2 }));
        assert!(!receipt.valid_for(&DiagnosticOperation::StopCapture { id: 1 }));
        Ok(())
    }
}
