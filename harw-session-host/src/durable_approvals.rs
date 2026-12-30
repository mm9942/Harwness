//! Durable [`ApprovalBackend`] over `harw-session-store` (S04).
//!
//! One approval is one [`ApprovalStore`] record pair per session: a pending
//! record (written at [`DurableApprovals::issue`]) and, after the first
//! successful [`ApprovalBackend::resolve`], an atomically persisted resolution
//! record. The store serializes resolution with a per-session file lock, so
//! exactly one caller across threads, hosts and restarts gets
//! [`ResolveOutcome::Resolved`]; everyone after sees
//! [`ResolveOutcome::AlreadyResolved`] with the winner's label.
//!
//! Choices worth knowing:
//! - The wire [`ApprovalRequest`] is stored as a payload next to the pending
//!   record (the store record itself only has ids), so `pending` can replay
//!   it on attach after a restart.
//! - The resolver is the *host-derived actor* of the responding connection.
//!   It is recorded in the resolution; it is not required to equal the actor
//!   bound at issuance (the host authorizes responders before calling).
//! - The durable request's wire deadline is checked at the ledger write.
//!   The host's timestamp anchors the advancing decision clock. The store
//!   TTL is set far out so it never undercuts the normal wire deadline.
//! - Fail closed: an undecodable pending, payload or resolution record is a
//!   [`HostError::Storage`], never `Resolved`, `NotFound` or "no approvals".
//! - The store lock is non-blocking. A resolver that loses the lock race
//!   retries briefly and then reports what the winner persisted.

use std::path::Path;
use std::time::{Duration, Instant};

use harw_protocol::ApprovalRequest;
use harw_session_store::{
    ApprovalRecord, ApprovalStore, SessionStoreError, approval::HostedApprovalResponse,
};
use harw_types::{
    ApprovalActor, ApprovalId, Clock, ItemId, ReviewDecision, SessionId, TenantId, ToolCallId,
};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;

use crate::approvals::{ApprovalBackend, ApprovalReplay, ResolveOutcome, validate_response};
use crate::error::HostError;
use crate::identity::actor_label;

/// Store TTL: effectively unbounded, so the request's `timeout_at` rules.
const STORE_TTL: SignedDuration = SignedDuration::from_hours(24 * 365 * 10);

/// How often a resolver retries a contended session lock (5 ms apart).
const LOCK_RETRIES: u32 = 400;
const LOCK_BACKOFF: Duration = Duration::from_millis(5);

/// [`ApprovalBackend`] persisted through the session store.
#[derive(Debug)]
pub struct DurableApprovals {
    store: ApprovalStore,
}

/// Fixed time of an already observed host timeout.
struct At(Timestamp);

impl Clock for At {
    fn now(&self) -> Timestamp {
        self.0
    }
}

/// Advance from the host's decision timestamp across storage work and retries.
struct ResolutionClock {
    initial: Timestamp,
    started: Instant,
}

impl Clock for ResolutionClock {
    fn now(&self) -> Timestamp {
        let elapsed =
            SignedDuration::try_from(self.started.elapsed()).unwrap_or(SignedDuration::MAX);
        self.initial.checked_add(elapsed).unwrap_or(Timestamp::MAX)
    }
}

fn item_id(request: &ApprovalId) -> Result<ItemId, HostError> {
    ItemId::try_from_str(request.as_str())
        .map_err(|error| HostError::Protocol(format!("approval id: {error}")))
}

fn storage(error: SessionStoreError) -> HostError {
    HostError::Storage(error.to_string())
}

impl DurableApprovals {
    pub(crate) fn patch_store(&self) -> &ApprovalStore { &self.store }

    /// Backend rooted at the session store directory `root`.
    ///
    /// No file is touched until the first call; a missing directory is an
    /// empty backend, and state written by an earlier process is visible.
    ///
    /// # Errors
    /// Never fails today; the `Result` keeps room for storage validation.
    pub fn open(root: &Path) -> Result<Self, HostError> {
        Ok(Self {
            store: ApprovalStore::with_ttl(root, STORE_TTL),
        })
    }

    /// Durably record a new pending `request` for `session`.
    ///
    /// `bound` is the actor recorded in the store record (the authority the
    /// request was issued for). Reusing a request id is refused.
    ///
    /// # Errors
    /// [`HostError::Protocol`] for an unusable id or a duplicate,
    /// [`HostError::Storage`] otherwise.
    pub fn issue(
        &self,
        session: &SessionId,
        request: &ApprovalRequest,
        bound: &ApprovalActor,
        tenant: Option<TenantId>,
    ) -> Result<(), HostError> {
        let id = item_id(&request.id)?;
        let call_id = ToolCallId::try_from_str(request.work_id.as_str())
            .map_err(|error| HostError::Protocol(format!("work id: {error}")))?;
        let record = ApprovalRecord {
            request: id,
            session: session.clone(),
            call_id,
            actor: bound.clone(),
            issued_at: request.requested_at,
            tenant,
        };
        let payload = serde_json::to_value(request)
            .map_err(|error| HostError::Storage(format!("approval payload: {error}")))?;
        self.store
            .issue_with_payload(&record, &payload)
            .map_err(|error| match error {
                SessionStoreError::ApprovalAlreadyExists { .. } => {
                    HostError::Protocol("approval request already issued".into())
                }
                other => storage(other),
            })
    }

    fn load_request_payload(
        &self,
        session: &SessionId,
        id: &ItemId,
    ) -> Result<(ApprovalRequest, serde_json::Value), HostError> {
        self.read_payload(session, id)?
            .ok_or_else(|| HostError::Storage(format!("approval {id} has no payload")))
    }

    fn read_payload(
        &self,
        session: &SessionId,
        id: &ItemId,
    ) -> Result<Option<(ApprovalRequest, serde_json::Value)>, HostError> {
        let Some(payload) = self.store.payload(session, id).map_err(storage)? else {
            return Ok(None);
        };
        let request = ApprovalRequest::deserialize(&payload).map_err(|error| {
            HostError::Storage(format!("approval {id} payload corrupt: {error}"))
        })?;
        if request.id.as_str() != id.as_str() {
            return Err(HostError::Storage(format!(
                "approval {id} payload is keyed to another id"
            )));
        }
        Ok(Some((request, payload)))
    }

    /// `AlreadyResolved` from the persisted resolution, fail-closed.
    fn already_resolved(
        &self,
        session: &SessionId,
        id: &ItemId,
    ) -> Result<Option<ResolveOutcome>, HostError> {
        Ok(self
            .store
            .resolution(session, id)
            .map_err(storage)?
            .map(|resolution| {
                if resolution.is_timeout() {
                    ResolveOutcome::Expired
                } else {
                    ResolveOutcome::AlreadyResolved {
                        by: actor_label(&resolution.actor),
                    }
                }
            }))
    }

    fn resolve_with_clock(
        &self,
        request: &ApprovalId,
        decision: ReviewDecision,
        reason: Option<String>,
        actor: &ApprovalActor,
        clock: &dyn Clock,
    ) -> Result<ResolveOutcome, HostError> {
        self.resolve_bound(request, decision, reason, actor, clock, None)
    }

    fn resolve_bound(
        &self, request: &ApprovalId, decision: ReviewDecision, reason: Option<String>,
        actor: &ApprovalActor, clock: &dyn Clock, human: Option<(&harw_types::Principal, &TenantId)>,
    ) -> Result<ResolveOutcome, HostError> {
        let id = item_id(request)?;
        let Some(session) = self.store.find_session(&id).map_err(storage)? else {
            return Ok(ResolveOutcome::NotFound);
        };
        if let Some(done) = self.already_resolved(&session, &id)? {
            return Ok(done);
        }
        let (request, payload) = self.load_request_payload(&session, &id)?;
        if request.is_expired(clock.now()) {
            return Ok(ResolveOutcome::Expired);
        }
        validate_response(&request, decision, reason.as_deref())?;
        for attempt in 0..=LOCK_RETRIES {
            let expected = HostedApprovalResponse { actor, payload: &payload };
            let result = match human {
                Some((principal, tenant)) => self.store.resolve_hosted_human(
                    &session, &id, decision, reason.clone(), expected, clock, principal, tenant,
                ),
                None => self.store.resolve_hosted_response(
                    &session, &id, decision, reason.clone(), expected, clock,
                ),
            };
            match result {
                Ok(_) => return Ok(ResolveOutcome::Resolved),
                Err(SessionStoreError::ApprovalAlreadyResolved { .. }) => {
                    return self.already_resolved(&session, &id)?.ok_or_else(|| {
                        HostError::Storage("resolution vanished after conflict".into())
                    });
                }
                Err(SessionStoreError::ApprovalExpired { .. }) => {
                    return Ok(ResolveOutcome::Expired);
                }
                Err(SessionStoreError::ApprovalNotFound { .. }) => {
                    return Ok(ResolveOutcome::NotFound);
                }
                Err(SessionStoreError::LockContended { .. }) if attempt < LOCK_RETRIES => {
                    // Another resolver holds the session lock. If it already
                    // persisted its resolution we lost the race cleanly.
                    if let Some(done) = self.already_resolved(&session, &id)? {
                        return Ok(done);
                    }
                    std::thread::sleep(LOCK_BACKOFF);
                }
                Err(other) => return Err(storage(other)),
            }
        }
        Err(HostError::Storage("approval lock stayed contended".into()))
    }

    fn read_pending(
        &self,
        session: &SessionId,
        allow_incomplete: bool,
    ) -> Result<(ApprovalReplay, Vec<ApprovalId>), HostError> {
        let now = jiff::Timestamp::now();
        let records = self
            .store
            .pending_for_session(session, &At(now))
            .map_err(storage)?;
        let mut replay = ApprovalReplay {
            requests: Vec::with_capacity(records.len()),
            incomplete: false,
        };
        let mut unbound = Vec::new();
        for record in records {
            let id = &record.request;
            match self.read_payload(session, id) {
                // Checkout content belongs only on the originating review queue.
                // Neither observers nor a replacement attachment inherit it.
                Ok(Some((_, payload))) if payload["kind"]["tool_name"] == "coding.publish-reviewed.v1" => {}
                Ok(Some((request, _))) if !request.is_expired(now) => replay.requests.push(request),
                Ok(Some(_)) => {}
                // The core can issue a pending row before the bridge marks
                // the turn and binds its wire request. Only an absent payload
                // on an unmarked, unambiguous row is a candidate. Never
                // reconstruct a request or acknowledge the record here.
                Ok(None) if allow_incomplete => {
                    if matches!(self.store.is_hosted_turn(session, id), Ok(false))
                        && matches!(self.store.find_session(id), Ok(Some(owner)) if &owner == session)
                        && let Ok(request) = ApprovalId::try_from_str(id.as_str())
                    {
                        unbound.push(request);
                    } else {
                        replay.incomplete = true;
                    }
                }
                Ok(None) => {
                    return Err(HostError::Storage(format!("approval {id} has no payload")));
                }
                Err(HostError::Storage(_)) if allow_incomplete => {
                    replay.incomplete = true;
                }
                Err(error) => return Err(error),
            }
        }
        replay.requests.sort_by(|left, right| {
            left.requested_at
                .cmp(&right.requested_at)
                .then_with(|| left.id.as_str().cmp(right.id.as_str()))
        });
        Ok((replay, unbound))
    }
}

impl ApprovalBackend for DurableApprovals {
    fn durable(&self) -> Option<&DurableApprovals> { Some(self) }

    fn pending(&self, session: &SessionId) -> Result<Vec<ApprovalRequest>, HostError> {
        Ok(self.read_pending(session, false)?.0.requests)
    }

    fn pending_for_attachment(&self, session: &SessionId) -> Result<ApprovalReplay, HostError> {
        let (mut replay, unbound) = self.read_pending(session, true)?;
        replay.incomplete |= !unbound.is_empty();
        Ok(replay)
    }

    fn pending_with_unbound_ids(
        &self,
        session: &SessionId,
    ) -> Result<(ApprovalReplay, Vec<ApprovalId>), HostError> {
        self.read_pending(session, true)
    }

    fn session_of(&self, request: &ApprovalId) -> Result<Option<SessionId>, HostError> {
        let id = item_id(request)?;
        self.store.find_session(&id).map_err(storage)
    }

    fn is_pending_hosted_turn(
        &self,
        session: &SessionId,
        request: &ApprovalId,
    ) -> Result<bool, HostError> {
        let id = item_id(request)?;
        if self
            .store
            .resolution(session, &id)
            .map_err(storage)?
            .is_some()
        {
            return Ok(false);
        }
        if self.store.is_hosted_turn(session, &id).map_err(storage)? {
            return Ok(true);
        }
        // The old driver stored the actual tool call ID and generated a
        // separate wire WorkId. Independently issued approvals store the
        // wire WorkId as their call ID. Keep those resolvable on restart.
        let record = self.store.pending(session, &id).map_err(storage)?;
        if record.session != *session || record.request != id {
            return Err(HostError::Storage(
                "approval record is keyed to another path".into(),
            ));
        }
        let Some((wire, _)) = self.read_payload(session, &id)? else {
            // An unmarked legacy row can have no request details. A stale
            // reply must not turn a normal refusal into a transport failure
            // or consume a row the bridge could still be preparing.
            return Err(HostError::Denied(
                "This approval has no request details and cannot be answered.".into(),
            ));
        };
        Ok(record.call_id.as_str() != wire.work_id.as_str())
    }

    fn resolve(
        &self,
        request: &ApprovalId,
        decision: ReviewDecision,
        reason: Option<String>,
        actor: &ApprovalActor,
        now: jiff::Timestamp,
    ) -> Result<ResolveOutcome, HostError> {
        let clock = ResolutionClock {
            initial: now,
            started: Instant::now(),
        };
        self.resolve_with_clock(request, decision, reason, actor, &clock)
    }

    fn resolve_at_ingress(
        &self, request: &ApprovalId, decision: ReviewDecision, reason: Option<String>,
        identity: &crate::identity::ClientIdentity, tenant: Option<&TenantId>, now: Timestamp,
    ) -> Result<ResolveOutcome, HostError> {
        if identity.agent.is_some() || identity.principal.kind() == harw_types::PrincipalKind::Model {
            return Err(HostError::Denied("model cannot authorize its own request".into()));
        }
        let clock = ResolutionClock { initial: now, started: Instant::now() };
        // Do not infer a tenant or human from a channel handle or a display label.
        let human = tenant.filter(|t| identity.tenant.as_ref() == Some(*t)
            && identity.principal.kind() == harw_types::PrincipalKind::Human
            && matches!(&identity.actor, ApprovalActor::Operator { id } if id == identity.principal.id()))
            .map(|t| (&identity.principal, t));
        self.resolve_bound(request, decision, reason, &identity.actor, &clock, human)
    }

    fn expire(
        &self,
        session: &SessionId,
        request: &ApprovalRequest,
        now: jiff::Timestamp,
    ) -> Result<bool, HostError> {
        if !request.is_expired(now) {
            return Ok(false);
        }
        let id = item_id(&request.id)?;
        let payload = serde_json::to_value(request)
            .map_err(|error| HostError::Storage(format!("approval payload: {error}")))?;
        match self
            .store
            .record_host_timeout(session, &id, &payload, &At(now))
        {
            Ok(_) => Ok(true),
            Err(SessionStoreError::ApprovalAlreadyResolved { .. }) => {
                Ok(self.already_resolved(session, &id)? == Some(ResolveOutcome::Expired))
            }
            Err(SessionStoreError::ApprovalNotFound { .. }) => Ok(false),
            Err(error) => Err(storage(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use harw_protocol::approvals::ApprovalKind;
    use harw_types::{RiskLevel, TurnId, WorkId};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct DeadlineAtCommit {
        samples: AtomicUsize,
        before: Timestamp,
        deadline: Timestamp,
    }

    impl Clock for DeadlineAtCommit {
        fn now(&self) -> Timestamp {
            if self.samples.fetch_add(1, Ordering::SeqCst) == 0 {
                self.before
            } else {
                self.deadline
            }
        }
    }

    #[test]
    fn wire_approval_expiring_between_preflight_and_ledger_write_is_not_resolved() -> TestResult {
        let directory = tempfile::tempdir()?;
        let backend = DurableApprovals::open(directory.path())?;
        let session = SessionId::new();
        let requested_at = Timestamp::UNIX_EPOCH;
        let timeout_at = requested_at.checked_add(SignedDuration::from_secs(2))?;
        let before = requested_at.checked_add(SignedDuration::from_secs(1))?;
        let request = ApprovalRequest {
            id: ApprovalId::new(),
            work_id: WorkId::new(),
            kind: ApprovalKind::Exec {
                turn_id: TurnId::new(),
                command: vec!["true".into()],
                cwd: "/".into(),
                reasoning: None,
            },
            summary: "Review fixture operation".into(),
            risk: RiskLevel::Low,
            requested_at,
            timeout_at,
            decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
        };
        let actor = ApprovalActor::Operator {
            id: "fixture-operator".into(),
        };
        backend.issue(&session, &request, &actor, None)?;
        let clock = DeadlineAtCommit {
            samples: AtomicUsize::new(0),
            before,
            deadline: timeout_at,
        };
        let outcome = backend.resolve_with_clock(
            &request.id,
            ReviewDecision::Approved,
            None,
            &actor,
            &clock,
        )?;
        assert_eq!(outcome, ResolveOutcome::Expired);
        assert_eq!(clock.samples.load(Ordering::SeqCst), 2);
        let id = item_id(&request.id)?;
        assert!(backend.store.resolution(&session, &id)?.is_none());

        // The rejected decision leaves the pending row for the independent
        // host timer, which can record the exact timeout once.
        assert!(backend.expire(&session, &request, timeout_at)?);
        assert!(
            backend
                .store
                .resolution(&session, &id)?
                .is_some_and(|row| row.is_timeout())
        );

        let valid = ApprovalRequest {
            id: ApprovalId::new(),
            ..request
        };
        backend.issue(&session, &valid, &actor, None)?;
        assert_eq!(
            backend.resolve_with_clock(
                &valid.id,
                ReviewDecision::Approved,
                None,
                &actor,
                &At(before)
            )?,
            ResolveOutcome::Resolved,
        );
        let valid_id = item_id(&valid.id)?;
        assert_eq!(
            backend
                .store
                .resolution(&session, &valid_id)?
                .map(|row| row.resolved_at),
            Some(before),
        );
        Ok(())
    }
}
