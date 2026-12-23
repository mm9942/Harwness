//! Separately granted observation and control of sessions on one target node.
//! No path, model, tool, command, approval answer, actor, owner or tenant can
//! enter a request. Rights are only given and revoked locally on the target
//! node, so there is no action for either. Each right stands alone, and a
//! notice about a pending approval can never be used to answer it.
//!
//! A follow is one bounded read after a cursor, because the carrier serves a
//! single request. The host checks the right again for every read, which is
//! also how a revoke ends a follow.

use std::num::NonZeroU64;

use harw_types::{NodeId, SessionId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
    AssistantHistoryRole, AssistantInstanceRef, DefinitionRef, UiaProtocolError,
    notebook2::{filled, fresh, page, token},
    scope_id,
    workbench::id_valid,
};

pub const ASSISTANT_SESSIONS_PAGE: usize = 20;
pub const ASSISTANT_SESSION_MESSAGES_PAGE: usize = 8;
pub const ASSISTANT_SESSION_TEXT_BYTES: usize = 4096;
pub const ASSISTANT_SESSION_SELECTION: usize = 32;
/// Longest remaining validity of the steer and cancel rights.
pub const ASSISTANT_SESSION_CONTROL_HOURS: i64 = 24;
const MAX_OFFSET: u16 = 512;
const RIGHTS: usize = 6;

fn session_id(session: &SessionId) -> bool {
    scope_id(session.as_str())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSessionRight {
    ObserveMetadata,
    ReadHistory,
    Follow,
    Steer,
    Cancel,
    /// Learn that an approval is pending, never answer it.
    ApprovalNotices,
}

// Braces on variants without data make serde refuse unknown fields there
// too. A plain unit variant of a tagged enum silently ignores them.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSessionScope {
    All {},
    Selected { sessions: Vec<SessionId> },
}

impl AssistantSessionScope {
    /// Whether a selection is bounded, distinct and well-formed.
    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::All {} => true,
            Self::Selected { sessions } => {
                (1..=ASSISTANT_SESSION_SELECTION).contains(&sessions.len())
                    && sessions.iter().enumerate().all(|(index, session)| {
                        session_id(session) && !sessions[..index].contains(session)
                    })
            }
        }
    }

    /// Whether this one session is inside the scope.
    #[must_use]
    pub fn covers(&self, session: &SessionId) -> bool {
        match self {
            Self::All {} => true,
            Self::Selected { sessions } => sessions.contains(session),
        }
    }
}

/// Current right as reported by the target node, not a bearer grant.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSessionGrant {
    pub right: AssistantSessionRight,
    pub revision: NonZeroU64,
    pub scope: AssistantSessionScope,
    pub expires_at: Timestamp,
}

impl AssistantSessionGrant {
    fn valid(&self, checked_at: Timestamp) -> bool {
        use AssistantSessionRight as Right;
        self.scope.valid()
            && self.expires_at > checked_at
            && (!matches!(self.right, Right::Steer | Right::Cancel)
                || self.expires_at.duration_since(checked_at)
                    <= SignedDuration::from_hours(ASSISTANT_SESSION_CONTROL_HOURS))
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSessionChange {
    /// Queue one owner-confirmed text for the running session.
    Steer {
        session: SessionId,
        expected: u64,
        text: String,
    },
    Cancel {
        session: SessionId,
        expected: u64,
    },
}

impl AssistantSessionChange {
    #[must_use]
    pub fn session(&self) -> &SessionId {
        match self {
            Self::Steer { session, .. } | Self::Cancel { session, .. } => session,
        }
    }

    fn right(&self) -> AssistantSessionRight {
        match self {
            Self::Steer { .. } => AssistantSessionRight::Steer,
            Self::Cancel { .. } => AssistantSessionRight::Cancel,
        }
    }

    fn valid(&self) -> bool {
        session_id(self.session())
            && match self {
                Self::Steer { expected, text, .. } => {
                    (1..u64::MAX).contains(expected)
                        && filled(text, ASSISTANT_SESSION_TEXT_BYTES, true)
                }
                Self::Cancel { expected, .. } => (1..u64::MAX).contains(expected),
            }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSessionAction {
    /// Current rights only, without any session.
    Inspect {},
    List {
        offset: u16,
    },
    /// Newest messages first, all before the cursor.
    History {
        session: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<u64>,
    },
    /// Oldest events first, all after the cursor.
    Follow {
        session: SessionId,
        after: u64,
    },
    Notices {
        offset: u16,
    },
    Preview {
        change: AssistantSessionChange,
    },
    /// Repeats the exact previewed change. The same `request_id` returns the
    /// stored receipt and never sends the change again.
    Apply {
        change: AssistantSessionChange,
        request_id: String,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantSessionAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }

    /// The one right this action needs. No other right implies it.
    #[must_use]
    pub fn right(&self) -> Option<AssistantSessionRight> {
        use AssistantSessionRight as Right;
        match self {
            Self::Inspect {} => None,
            Self::List { .. } => Some(Right::ObserveMetadata),
            Self::History { .. } => Some(Right::ReadHistory),
            Self::Follow { .. } => Some(Right::Follow),
            Self::Notices { .. } => Some(Right::ApprovalNotices),
            Self::Preview { change } | Self::Apply { change, .. } => Some(change.right()),
        }
    }

    /// None for an action without one exact session.
    #[must_use]
    pub fn session(&self) -> Option<&SessionId> {
        match self {
            Self::Inspect {} | Self::List { .. } | Self::Notices { .. } => None,
            Self::History { session, .. } | Self::Follow { session, .. } => Some(session),
            Self::Preview { change } | Self::Apply { change, .. } => Some(change.session()),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSessionRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtained by an Inspect, then bound to every other action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    /// Target node of the sessions. Naming it proves no access to it.
    pub node: NodeId,
    pub action: AssistantSessionAction,
}

impl AssistantSessionRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantSessionAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let bound = self.sharing_revision.is_some();
        let valid = scope_id(self.node.as_str())
            && match &self.action {
                A::Inspect {} => true,
                A::List { offset } | A::Notices { offset } => bound && *offset <= MAX_OFFSET,
                A::History { session, before } => {
                    bound && session_id(session) && *before != Some(0)
                }
                A::Follow { session, .. } => bound && session_id(session),
                A::Preview { change } => bound && change.valid(),
                A::Apply {
                    change,
                    request_id,
                    review,
                    ..
                } => bound && change.valid() && id_valid(request_id) && token(review),
            };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSessionState {
    Idle,
    Running,
    WaitingForApproval,
    WaitingForChild,
    Queued,
    Interrupted,
    Failed,
    Closed,
    /// The node cannot tell. This does not mean idle or closed.
    Unknown,
}

/// Metadata only. There is no field for a path, model, tenant or content.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSessionRow {
    pub session: SessionId,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub state: AssistantSessionState,
    /// None if the node did not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<Timestamp>,
    pub updated_at: Timestamp,
}

impl AssistantSessionRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        session_id(&self.session)
            && self.revision > 0
            && self
                .name
                .as_deref()
                .is_none_or(|name| filled(name, 256, false))
            && self
                .created_at
                .is_none_or(|created| created <= self.updated_at)
            && self.updated_at <= checked_at
    }
}

/// Untrusted transcript text. Clients render it as data.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSessionMessage {
    pub sequence: u64,
    /// None if the capture time is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<Timestamp>,
    pub role: AssistantHistoryRole,
    pub text: String,
    pub truncated: bool,
}

impl AssistantSessionMessage {
    // Recorded text may hold any character, as in the personal history.
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.at.is_none_or(|time| time <= checked_at)
            && (1..=ASSISTANT_SESSION_TEXT_BYTES).contains(&self.text.len())
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSessionEvent {
    State {
        sequence: u64,
        at: Timestamp,
        state: AssistantSessionState,
    },
    /// Needs the separate right to read the history of this session.
    Message { message: AssistantSessionMessage },
}

impl AssistantSessionEvent {
    #[must_use]
    pub fn sequence(&self) -> u64 {
        match self {
            Self::State { sequence, .. } => *sequence,
            Self::Message { message } => message.sequence,
        }
    }
}

/// One pending approval on the node. It names no approval, kind or text, so
/// it cannot serve as an answer.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantApprovalNotice {
    pub notice: String,
    pub session: SessionId,
    pub requested_at: Timestamp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSessionControlState {
    /// Recorded for the node, which has not confirmed it yet.
    Requested,
    /// The session took the text. Only for a steer.
    Accepted,
    /// The session ended because of this cancel.
    Ended,
    /// There was nothing left to cancel.
    AlreadyEnded,
    /// Final answer. The change must not be sent again.
    OutcomeUnknown,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSessionReceipt {
    pub request_id: String,
    pub session: SessionId,
    pub state: AssistantSessionControlState,
    pub recorded_at: Timestamp,
    pub replay: bool,
}

impl AssistantSessionReceipt {
    fn valid_for(
        &self,
        change: &AssistantSessionChange,
        request_id: &str,
        checked_at: Timestamp,
    ) -> bool {
        use AssistantSessionControlState as S;
        let cancel = matches!(change, AssistantSessionChange::Cancel { .. });
        self.request_id == request_id
            && self.session == *change.session()
            && self.recorded_at <= checked_at
            && match self.state {
                S::Requested | S::OutcomeUnknown => true,
                S::Accepted => !cancel,
                S::Ended | S::AlreadyEnded => cancel,
            }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSessionResult {
    /// The answer to an Inspect is the list of rights in the reply.
    Rights {},
    Sessions {
        rows: Vec<AssistantSessionRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    History {
        session: SessionId,
        rows: Vec<AssistantSessionMessage>,
        /// Cursor for older messages.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<u64>,
    },
    Followed {
        session: SessionId,
        rows: Vec<AssistantSessionEvent>,
        /// Cursor for the next read, the last event or the unchanged start.
        next: u64,
        /// The session is over and has no event after `next`.
        ended: bool,
        /// Current state. None if the node did not report it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<AssistantSessionState>,
        /// Last recorded change of the session. Only together with a state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state_at: Option<Timestamp>,
    },
    Notices {
        rows: Vec<AssistantApprovalNotice>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Review {
        review: String,
        review_until: Timestamp,
    },
    Applied {
        receipt: AssistantSessionReceipt,
    },
    Conflict {
        /// None if the session does not exist.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_revision: Option<u64>,
    },
    NotGranted {
        right: AssistantSessionRight,
    },
    /// The target node is unknown or too old. It reported no rights.
    Unsupported {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSessionReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub node: NodeId,
    pub checked_at: Timestamp,
    /// End of this reply, at most one review window after the check.
    pub expires_at: Timestamp,
    /// Unexpired rights on the target node, at most one entry per right.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rights: Vec<AssistantSessionGrant>,
    pub result: AssistantSessionResult,
}

impl AssistantSessionReply {
    fn granted(&self, right: AssistantSessionRight) -> Option<&AssistantSessionGrant> {
        self.rights.iter().find(|grant| grant.right == right)
    }

    fn covers(&self, right: AssistantSessionRight, session: &SessionId) -> bool {
        self.granted(right)
            .is_some_and(|grant| grant.scope.covers(session))
    }

    /// Whether the reported rights permit this action. An action without an
    /// exact session is permitted by any scope, which then limits its rows.
    fn permits(&self, action: &AssistantSessionAction) -> bool {
        action.right().is_none_or(|right| match action.session() {
            Some(session) => self.covers(right, session),
            None => self.granted(right).is_some(),
        })
    }

    pub fn validate_for(&self, request: &AssistantSessionRequest) -> Result<(), UiaProtocolError> {
        use AssistantSessionAction as A;
        use AssistantSessionResult as R;
        use AssistantSessionRight as Right;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || self.node != request.node
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || !fresh(self.expires_at, self.checked_at)
            || self.rights.len() > RIGHTS
            || !self.rights.iter().enumerate().all(|(index, grant)| {
                grant.valid(self.checked_at)
                    && !self.rights[..index]
                        .iter()
                        .any(|other| other.right == grant.right)
            })
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let permitted = self.permits(&request.action);
        let valid = match (&request.action, &self.result) {
            (_, R::Unsupported {}) => self.rights.is_empty(),
            (action, R::NotGranted { right }) => action.right() == Some(*right) && !permitted,
            // Every other answer needs the exact right of its action.
            _ if !permitted => false,
            (A::Inspect {}, R::Rights {}) => true,
            (A::List { offset }, R::Sessions { rows, next_offset }) => {
                page(
                    *offset,
                    rows.len(),
                    *next_offset,
                    ASSISTANT_SESSIONS_PAGE,
                    MAX_OFFSET,
                ) && rows.iter().enumerate().all(|(index, row)| {
                    row.valid(self.checked_at)
                        && self.covers(Right::ObserveMetadata, &row.session)
                        && !rows[..index]
                            .iter()
                            .any(|other| other.session == row.session)
                })
            }
            (
                A::History { session, before },
                R::History {
                    session: found,
                    rows,
                    next,
                },
            ) => {
                found == session
                    && rows.len() <= ASSISTANT_SESSION_MESSAGES_PAGE
                    && rows.iter().all(|row| {
                        row.valid(self.checked_at)
                            && before.is_none_or(|before| row.sequence < before)
                    })
                    && rows.is_sorted_by(|a, b| a.sequence > b.sequence)
                    && next.is_none_or(|next| {
                        rows.len() == ASSISTANT_SESSION_MESSAGES_PAGE
                            && rows.last().is_some_and(|row| row.sequence == next)
                    })
            }
            (
                A::Follow { session, after },
                R::Followed {
                    session: found,
                    rows,
                    next,
                    state,
                    state_at,
                    ..
                },
            ) => {
                found == session
                    && state_at.is_none_or(|at| at <= self.checked_at)
                    && (state_at.is_none() || state.is_some())
                    && rows.len() <= ASSISTANT_SESSION_MESSAGES_PAGE
                    && rows.iter().all(|row| {
                        row.sequence() > *after
                            && match row {
                                AssistantSessionEvent::State { at, .. } => *at <= self.checked_at,
                                AssistantSessionEvent::Message { message } => {
                                    self.covers(Right::ReadHistory, session)
                                        && message.valid(self.checked_at)
                                }
                            }
                    })
                    && rows.is_sorted_by(|a, b| a.sequence() < b.sequence())
                    && *next == rows.last().map_or(*after, AssistantSessionEvent::sequence)
            }
            (A::Notices { offset }, R::Notices { rows, next_offset }) => {
                page(
                    *offset,
                    rows.len(),
                    *next_offset,
                    ASSISTANT_SESSIONS_PAGE,
                    MAX_OFFSET,
                ) && rows.iter().enumerate().all(|(index, row)| {
                    token(&row.notice)
                        && session_id(&row.session)
                        && row.requested_at <= self.checked_at
                        && self.covers(Right::ApprovalNotices, &row.session)
                        && !rows[..index].iter().any(|other| other.notice == row.notice)
                })
            }
            (
                A::Preview { .. },
                R::Review {
                    review,
                    review_until,
                },
            ) => {
                token(review)
                    && fresh(*review_until, self.checked_at)
                    && *review_until <= self.expires_at
            }
            (
                A::Apply {
                    change,
                    request_id,
                    review_until,
                    ..
                },
                R::Applied { receipt },
            ) => {
                receipt.valid_for(change, request_id, self.checked_at)
                    && (receipt.replay || fresh(*review_until, self.checked_at))
            }
            (A::Preview { .. } | A::Apply { .. }, R::Conflict { current_revision }) => {
                current_revision.is_none_or(|revision| revision > 0)
            }
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const DAY: i64 = 86_400;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn session(id: &str) -> TestResult<SessionId> {
        Ok(SessionId::try_from_str(id)?)
    }

    fn select(action: AssistantSessionAction) -> TestResult<AssistantSessionRequest> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7,
            "node":"laptop", "action":action
        }))?)
    }

    /// Every named right covers exactly the session `s1`.
    fn result(
        request: &AssistantSessionRequest,
        rights: &[AssistantSessionRight],
        result: AssistantSessionResult,
    ) -> TestResult<AssistantSessionReply> {
        Ok(AssistantSessionReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            node: request.node.clone(),
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: at(90)?,
            rights: rights
                .iter()
                .map(|right| -> TestResult<AssistantSessionGrant> {
                    Ok(AssistantSessionGrant {
                        right: *right,
                        revision: NonZeroU64::MIN,
                        scope: AssistantSessionScope::Selected {
                            sessions: vec![session("s1")?],
                        },
                        expires_at: at(DAY)?,
                    })
                })
                .collect::<TestResult<Vec<_>>>()?,
            result,
        })
    }

    fn steer() -> TestResult<AssistantSessionChange> {
        Ok(AssistantSessionChange::Steer {
            session: session("s1")?,
            expected: 1,
            text: "Stop after\nthe tests".into(),
        })
    }

    fn cancel() -> TestResult<AssistantSessionChange> {
        Ok(AssistantSessionChange::Cancel {
            session: session("s1")?,
            expected: 1,
        })
    }

    fn apply(change: AssistantSessionChange) -> TestResult<AssistantSessionRequest> {
        select(AssistantSessionAction::Apply {
            change,
            request_id: "steer-1".into(),
            review: "cd".repeat(32),
            review_until: at(90)?,
        })
    }

    fn applied(
        state: AssistantSessionControlState,
        replay: bool,
    ) -> TestResult<AssistantSessionResult> {
        Ok(AssistantSessionResult::Applied {
            receipt: AssistantSessionReceipt {
                request_id: "steer-1".into(),
                session: session("s1")?,
                state,
                recorded_at: Timestamp::UNIX_EPOCH,
                replay,
            },
        })
    }

    fn message(sequence: u64) -> AssistantSessionMessage {
        AssistantSessionMessage {
            sequence,
            at: None,
            role: AssistantHistoryRole::Assistant,
            text: "Tests pass".into(),
            truncated: false,
        }
    }

    #[test]
    fn control_is_bound_to_node_scope_revisions_and_review() -> TestResult {
        use AssistantSessionControlState as S;
        let rights = [AssistantSessionRight::Steer];
        let request = apply(steer()?)?;
        let answer = result(&request, &rights, applied(S::Accepted, false)?)?;
        answer.validate_for(&request)?;
        let copy: AssistantSessionRequest =
            serde_json::from_str(&serde_json::to_string(&request)?)?;
        assert!(copy == request);
        let copy: AssistantSessionReply = serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(copy == answer);

        for field in ["actor", "owner", "tenant", "path", "capability"] {
            for pointer in ["", "/action", "/action/change"] {
                let mut injected = json!(request);
                injected.pointer_mut(pointer).ok_or("object")?[field] = json!("other");
                assert!(serde_json::from_value::<AssistantSessionRequest>(injected).is_err());
            }
        }
        for injected in [
            json!({"kind":"inspect","path":"/tmp/private"}),
            json!({"kind":"grant","right":"steer"}),
            json!({"kind":"answer","notice":"cd".repeat(32)}),
        ] {
            assert!(serde_json::from_value::<AssistantSessionAction>(injected).is_err());
        }
        // A narrowed scope can never be read as every session.
        let scope = json!({"kind":"all","sessions":["s1"]});
        assert!(serde_json::from_value::<AssistantSessionScope>(scope).is_err());

        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        unbound.action = AssistantSessionAction::Inspect {};
        unbound.validate()?;
        for field in ["config_revision", "grant_revision", "sharing_revision"] {
            let mut wrong = json!(answer);
            wrong[field] = json!(99);
            assert!(
                serde_json::from_value::<AssistantSessionReply>(wrong)?
                    .validate_for(&request)
                    .is_err()
            );
        }
        let mut wrong = answer.clone();
        wrong.instance.key.scope.user_id = "other".into();
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.node = NodeId::try_from_str("desktop")?;
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.rights[0].expires_at = at(DAY + 1)?;
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.rights.push(wrong.rights[0].clone());
        assert!(wrong.validate_for(&request).is_err());
        for review in ["c".repeat(63), "CD".repeat(32)] {
            let bad = select(AssistantSessionAction::Apply {
                change: steer()?,
                request_id: "steer-1".into(),
                review,
                review_until: at(90)?,
            })?;
            assert!(bad.validate().is_err());
        }

        let mut late = answer;
        late.checked_at = at(500)?;
        late.expires_at = at(590)?;
        assert!(late.validate_for(&request).is_err());
        late.result = applied(S::OutcomeUnknown, true)?;
        late.validate_for(&request)?;

        let ended = result(&request, &rights, applied(S::Ended, false)?)?;
        assert!(ended.validate_for(&request).is_err());
        let request = apply(cancel()?)?;
        let rights = [AssistantSessionRight::Cancel];
        for (state, accepted) in [
            (S::Requested, true),
            (S::Accepted, false),
            (S::Ended, true),
            (S::AlreadyEnded, true),
            (S::OutcomeUnknown, true),
        ] {
            let answer = result(&request, &rights, applied(state, false)?)?;
            assert_eq!(answer.validate_for(&request).is_ok(), accepted);
        }
        Ok(())
    }

    #[test]
    fn every_right_stands_alone() -> TestResult {
        use AssistantSessionRight as Right;
        let review = |seconds| -> TestResult<AssistantSessionResult> {
            Ok(AssistantSessionResult::Review {
                review: "cd".repeat(32),
                review_until: at(seconds)?,
            })
        };
        let preview = select(AssistantSessionAction::Preview { change: cancel()? })?;
        result(&preview, &[Right::Cancel], review(90)?)?.validate_for(&preview)?;
        assert!(
            result(&preview, &[Right::Cancel], review(91)?)?
                .validate_for(&preview)
                .is_err()
        );
        assert!(
            result(&preview, &[Right::Steer], review(90)?)?
                .validate_for(&preview)
                .is_err()
        );
        let refused = AssistantSessionResult::NotGranted {
            right: Right::Cancel,
        };
        result(&preview, &[Right::Steer], refused.clone())?.validate_for(&preview)?;
        assert!(
            result(&preview, &[Right::Cancel], refused)?
                .validate_for(&preview)
                .is_err()
        );

        let list = select(AssistantSessionAction::List { offset: 0 })?;
        let sessions = |id: &str| -> TestResult<AssistantSessionResult> {
            Ok(AssistantSessionResult::Sessions {
                rows: vec![AssistantSessionRow {
                    session: session(id)?,
                    revision: 1,
                    name: Some("Build".into()),
                    state: AssistantSessionState::Unknown,
                    created_at: None,
                    updated_at: Timestamp::UNIX_EPOCH,
                }],
                next_offset: None,
            })
        };
        result(&list, &[Right::ObserveMetadata], sessions("s1")?)?.validate_for(&list)?;
        assert!(
            result(&list, &[Right::ObserveMetadata], sessions("s2")?)?
                .validate_for(&list)
                .is_err()
        );
        assert!(
            result(&list, &[Right::Steer], sessions("s1")?)?
                .validate_for(&list)
                .is_err()
        );
        let mut row = json!(sessions("s1")?);
        row["rows"][0]["path"] = json!("/home/private");
        assert!(serde_json::from_value::<AssistantSessionResult>(row).is_err());

        let old = AssistantSessionResult::Unsupported {};
        result(&list, &[], old.clone())?.validate_for(&list)?;
        assert!(
            result(&list, &[Right::Steer], old)?
                .validate_for(&list)
                .is_err()
        );

        let notices = select(AssistantSessionAction::Notices { offset: 0 })?;
        let notice = AssistantSessionResult::Notices {
            rows: vec![AssistantApprovalNotice {
                notice: "ef".repeat(32),
                session: session("s1")?,
                requested_at: Timestamp::UNIX_EPOCH,
            }],
            next_offset: None,
        };
        result(&notices, &[Right::ApprovalNotices], notice.clone())?.validate_for(&notices)?;
        assert!(
            result(&notices, &[Right::ObserveMetadata, Right::Steer], notice)?
                .validate_for(&notices)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn follow_and_history_are_bounded_cursor_reads() -> TestResult {
        use AssistantSessionRight as Right;
        let follow = select(AssistantSessionAction::Follow {
            session: session("s1")?,
            after: 4,
        })?;
        let followed = |rights: &[Right], rows, next| -> TestResult<bool> {
            Ok(result(
                &follow,
                rights,
                AssistantSessionResult::Followed {
                    session: session("s1")?,
                    rows,
                    next,
                    ended: false,
                    state: None,
                    state_at: None,
                },
            )?
            .validate_for(&follow)
            .is_ok())
        };
        let state = |sequence| AssistantSessionEvent::State {
            sequence,
            at: Timestamp::UNIX_EPOCH,
            state: AssistantSessionState::Running,
        };
        let text = |sequence| AssistantSessionEvent::Message {
            message: message(sequence),
        };
        let both = [Right::Follow, Right::ReadHistory];
        assert!(followed(&both, vec![state(5), text(7)], 7)?);
        assert!(followed(&[Right::Follow], vec![state(5)], 5)?);
        assert!(followed(&[Right::Follow], vec![], 4)?);
        assert!(!followed(&[Right::Follow], vec![], 5)?);
        assert!(!followed(&[Right::Follow], vec![text(5)], 5)?);
        assert!(!followed(&[Right::ReadHistory], vec![text(5)], 5)?);
        assert!(!followed(&both, vec![state(4)], 4)?);
        assert!(!followed(&both, vec![state(6), state(6)], 6)?);
        assert!(!followed(&both, (5..14).map(state).collect(), 13)?);

        // The state needs no history, but its time needs a state.
        let running = Some(AssistantSessionState::Running);
        let now = Some(Timestamp::UNIX_EPOCH);
        for (state, state_at, valid) in [
            (running, now, true),
            (running, None, true),
            (None, now, false),
            (running, Some(at(1)?), false),
        ] {
            let reply = result(
                &follow,
                &[Right::Follow],
                AssistantSessionResult::Followed {
                    session: session("s1")?,
                    rows: vec![],
                    next: 4,
                    ended: false,
                    state,
                    state_at,
                },
            )?;
            assert_eq!(reply.validate_for(&follow).is_ok(), valid);
        }
        // An older node reports neither, and nothing is added for it.
        let old = json!({"kind":"followed","session":"s1","rows":[],"next":4,"ended":false});
        let parsed: AssistantSessionResult = serde_json::from_value(old.clone())?;
        assert!(matches!(
            parsed,
            AssistantSessionResult::Followed {
                state: None,
                state_at: None,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&parsed)?, old);

        let history = select(AssistantSessionAction::History {
            session: session("s1")?,
            before: Some(20),
        })?;
        let read = |rows, next| -> TestResult<bool> {
            Ok(result(
                &history,
                &[Right::ReadHistory],
                AssistantSessionResult::History {
                    session: session("s1")?,
                    rows,
                    next,
                },
            )?
            .validate_for(&history)
            .is_ok())
        };
        let newest = (10..18).rev().map(message).collect::<Vec<_>>();
        assert!(read(newest.clone(), Some(10))?);
        assert!(!read(newest.clone(), Some(11))?);
        assert!(!read(newest[..2].to_vec(), Some(16))?);
        assert!(!read(vec![message(20)], None)?);
        assert!(!read(vec![message(3), message(4)], None)?);
        let mut long = message(3);
        long.text = "a".repeat(ASSISTANT_SESSION_TEXT_BYTES + 1);
        assert!(!read(vec![long], None)?);
        Ok(())
    }

    #[test]
    fn session_requests_are_bounded() -> TestResult {
        let accepted = |change| -> TestResult<bool> {
            Ok(select(AssistantSessionAction::Preview { change })?
                .validate()
                .is_ok())
        };
        assert!(accepted(steer()?)?);
        for text in [
            "  ".to_owned(),
            "a\u{202e}".to_owned(),
            "a".repeat(ASSISTANT_SESSION_TEXT_BYTES + 1),
        ] {
            assert!(!accepted(AssistantSessionChange::Steer {
                session: session("s1")?,
                expected: 1,
                text,
            })?);
        }
        for (id, expected) in [("s1", 0), ("s1", u64::MAX), ("s1\n", 1)] {
            assert!(!accepted(AssistantSessionChange::Cancel {
                session: session(id)?,
                expected,
            })?);
        }
        for (count, valid) in [(0, false), (1, true), (32, true), (33, false)] {
            let sessions = (0..count)
                .map(|index| session(&format!("s{index}")))
                .collect::<TestResult<Vec<_>>>()?;
            assert_eq!(AssistantSessionScope::Selected { sessions }.valid(), valid);
        }
        let twice = AssistantSessionScope::Selected {
            sessions: vec![session("s1")?, session("s1")?],
        };
        assert!(!twice.valid());
        let mut request = select(AssistantSessionAction::List { offset: 513 })?;
        assert!(request.validate().is_err());
        request.action = AssistantSessionAction::List { offset: 0 };
        request.validate()?;
        request.node = NodeId::try_from_str("a\nb")?;
        assert!(request.validate().is_err());
        Ok(())
    }
}
