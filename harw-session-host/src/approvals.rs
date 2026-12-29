//! Approval resolution for hosted sessions (PL-65 §2.4 "Approvals").
//!
//! First writer wins: the backend performs one durable state transition and
//! every later responder gets [`ResolveOutcome::AlreadyResolved`]. The actor
//! is always the host-derived actor of the responding connection.

use std::collections::HashMap;
use std::sync::Mutex;

use harw_protocol::ApprovalRequest;
use harw_types::{APPROVAL_TIMEOUT_REASON, ApprovalActor, ApprovalId, ReviewDecision, SessionId};

use crate::error::HostError;
use crate::identity::actor_label;

/// Result of one resolve attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveOutcome {
    Resolved,
    AlreadyResolved { by: String },
    Expired,
    NotFound,
}

/// Displayable requests recovered from a session's approval store.
#[derive(Default)]
pub struct ApprovalReplay {
    pub requests: Vec<ApprovalRequest>,
    pub incomplete: bool,
}

/// Durable approval state as the host needs it.
pub trait ApprovalBackend: Send + Sync {
    /// Only the mounted durable backend can issue a patch continuation.
    fn durable(&self) -> Option<&crate::DurableApprovals> { None }

    /// Strict read of the pending requests of one session.
    fn pending(&self, session: &SessionId) -> Result<Vec<ApprovalRequest>, HostError>;

    /// Read the requests that can be shown when attaching a session.
    fn pending_for_attachment(&self, session: &SessionId) -> Result<ApprovalReplay, HostError> {
        Ok(ApprovalReplay {
            requests: self.pending(session)?,
            incomplete: false,
        })
    }

    /// Separate legacy records that have no wire request from a partial replay.
    /// Only the host holding the slot and epoch can check whether an ID still
    /// belongs to a live turn or gateway waiter. Other backends stay strict.
    fn pending_with_unbound_ids(
        &self,
        session: &SessionId,
    ) -> Result<(ApprovalReplay, Vec<ApprovalId>), HostError> {
        Ok((self.pending_for_attachment(session)?, Vec::new()))
    }

    /// Session a request belongs to, if the request exists.
    fn session_of(&self, request: &ApprovalId) -> Result<Option<SessionId>, HostError>;

    /// Identifies a pending request whose continuation requires this host's live
    /// turn. Legacy and independently issued requests have no such marker.
    fn is_pending_hosted_turn(
        &self,
        _session: &SessionId,
        _request: &ApprovalId,
    ) -> Result<bool, HostError> {
        Ok(false)
    }

    /// Resolve a request. Exactly one caller ever gets `Resolved`.
    fn resolve(
        &self,
        request: &ApprovalId,
        decision: ReviewDecision,
        reason: Option<String>,
        actor: &ApprovalActor,
        now: jiff::Timestamp,
    ) -> Result<ResolveOutcome, HostError>;

    /// The caller has already checked transport, session, capability and
    /// revocation. A legacy backend can resolve but cannot attest a job.
    fn resolve_at_ingress(
        &self, request: &ApprovalId, decision: ReviewDecision, reason: Option<String>,
        identity: &crate::identity::ClientIdentity, tenant: Option<&harw_types::TenantId>,
        now: jiff::Timestamp,
    ) -> Result<ResolveOutcome, HostError> {
        let _ = tenant;
        self.resolve(request, decision, reason, &identity.actor, now)
    }

    /// Record a timeout on the exact parked request. A true result means
    /// a host timeout was persisted. A user decision cannot be overwritten.
    fn expire(
        &self,
        _session: &SessionId,
        _request: &ApprovalRequest,
        _now: jiff::Timestamp,
    ) -> Result<bool, HostError> {
        Ok(false)
    }
}

#[derive(Debug)]
enum Entry {
    Pending {
        session: SessionId,
        request: Box<ApprovalRequest>,
    },
    Resolved {
        session: SessionId,
        by: String,
        timed_out: bool,
    },
}

/// In-memory backend: used by tests and by drivers that keep approvals in
/// process. The mutex makes resolution a single atomic transition.
#[derive(Debug, Default)]
pub struct MemoryApprovals {
    entries: Mutex<HashMap<ApprovalId, Entry>>,
}

impl MemoryApprovals {
    /// Empty backend.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a new pending request for `session`.
    pub fn issue(&self, session: &SessionId, request: ApprovalRequest) -> Result<(), HostError> {
        let mut entries = self.lock()?;
        if entries.contains_key(&request.id) {
            return Err(HostError::Protocol(
                "approval request already issued".into(),
            ));
        }
        entries.insert(
            request.id.clone(),
            Entry::Pending {
                session: session.clone(),
                request: Box::new(request),
            },
        );
        Ok(())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, HashMap<ApprovalId, Entry>>, HostError> {
        self.entries
            .lock()
            .map_err(|_| HostError::Storage("approval table poisoned".into()))
    }
}

impl ApprovalBackend for MemoryApprovals {
    fn pending(&self, session: &SessionId) -> Result<Vec<ApprovalRequest>, HostError> {
        let entries = self.lock()?;
        let mut pending: Vec<ApprovalRequest> = entries
            .values()
            .filter_map(|entry| match entry {
                Entry::Pending {
                    session: owner,
                    request,
                } if owner == session => Some((**request).clone()),
                _ => None,
            })
            .collect();
        pending.sort_by_key(|request| request.requested_at);
        Ok(pending)
    }

    fn session_of(&self, request: &ApprovalId) -> Result<Option<SessionId>, HostError> {
        let entries = self.lock()?;
        Ok(entries.get(request).map(|entry| match entry {
            Entry::Pending { session, .. } | Entry::Resolved { session, .. } => session.clone(),
        }))
    }

    fn resolve(
        &self,
        request: &ApprovalId,
        decision: ReviewDecision,
        reason: Option<String>,
        actor: &ApprovalActor,
        now: jiff::Timestamp,
    ) -> Result<ResolveOutcome, HostError> {
        let mut entries = self.lock()?;
        let Some(entry) = entries.get(request) else {
            return Ok(ResolveOutcome::NotFound);
        };
        match entry {
            Entry::Resolved {
                timed_out: true, ..
            } => Ok(ResolveOutcome::Expired),
            Entry::Resolved { by, .. } => Ok(ResolveOutcome::AlreadyResolved { by: by.clone() }),
            Entry::Pending {
                session,
                request: pending,
            } => {
                if pending.is_expired(now) {
                    return Ok(ResolveOutcome::Expired);
                }
                validate_response(pending, decision, reason.as_deref())?;
                let session = session.clone();
                entries.insert(
                    request.clone(),
                    Entry::Resolved {
                        session,
                        by: actor_label(actor),
                        timed_out: false,
                    },
                );
                Ok(ResolveOutcome::Resolved)
            }
        }
    }

    fn expire(
        &self,
        session: &SessionId,
        request: &ApprovalRequest,
        now: jiff::Timestamp,
    ) -> Result<bool, HostError> {
        let mut entries = self.lock()?;
        match entries.get(&request.id) {
            Some(Entry::Pending {
                session: owner,
                request: pending,
            }) if owner == session
                && same_approval(pending, request)
                && pending.is_expired(now) =>
            {
                entries.insert(
                    request.id.clone(),
                    Entry::Resolved {
                        session: session.clone(),
                        by: "approval timeout".into(),
                        timed_out: true,
                    },
                );
                Ok(true)
            }
            Some(Entry::Resolved {
                session: owner,
                timed_out: true,
                ..
            }) => Ok(owner == session),
            _ => Ok(false),
        }
    }
}

pub(crate) fn same_approval(left: &ApprovalRequest, right: &ApprovalRequest) -> bool {
    left.id == right.id
        && left.work_id == right.work_id
        && left.requested_at == right.requested_at
        && left.timeout_at == right.timeout_at
}

/// Decode the reply for the exact question payload stored by the host.
pub fn question_result(
    request: &ApprovalRequest,
    reply: Option<&str>,
) -> Result<Option<serde_json::Value>, HostError> {
    let Some(arguments) = request.kind.question_arguments() else {
        return Ok(None);
    };
    let reply =
        reply.ok_or_else(|| HostError::Denied("Answer the questions before submitting".into()))?;
    let answer = harw_tool_plan::ask_user::parse_hosted_answer(arguments, reply)
        .map_err(HostError::Denied)?;
    Ok(Some(harw_tool_plan::ask_user::answer_json(&answer)))
}

pub(crate) fn validate_response(
    request: &ApprovalRequest,
    decision: ReviewDecision,
    reason: Option<&str>,
) -> Result<(), HostError> {
    if !request.decisions.contains(&decision) {
        return Err(HostError::Denied(
            "This decision is unavailable for the request".into(),
        ));
    }
    if reason == Some(APPROVAL_TIMEOUT_REASON) {
        return Err(HostError::Denied(
            "The host records approval timeouts".into(),
        ));
    }
    if decision != ReviewDecision::Rejected {
        question_result(request, reason)?;
    }
    Ok(())
}
