//! Pending control requests and terminal observations for one session source.

use std::collections::{HashMap, HashSet, VecDeque, hash_map::Entry};
use std::sync::Arc;

use harw_protocol::ApprovalRequest;
use harw_types::{ApprovalId, ContentDigest, ReviewDecision};
use jiff::Timestamp;

const RETAINED_RESOLUTIONS: usize = 256;

/// Identity of one local submission. A late error for this submission must
/// never release a later retry of the same approval.
#[derive(Clone)]
pub struct ApprovalResponseAttempt(Arc<()>);

/// Exact request acknowledged by a correlated response RPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequestIdentity {
    id: ApprovalId,
    digest: ContentDigest,
}

impl ApprovalRequestIdentity {
    pub fn from_request(request: &ApprovalRequest) -> Option<Self> {
        let mut value = serde_json::to_value(request).ok()?;
        value.sort_all_objects();
        let bytes = serde_json::to_vec(&value).ok()?;
        Some(Self {
            id: request.id.clone(),
            digest: ContentDigest::of(&bytes),
        })
    }

    pub fn id(&self) -> &ApprovalId {
        &self.id
    }

    pub fn matches(&self, request: &ApprovalRequest) -> bool {
        self.id == request.id && Self::from_request(request).as_ref() == Some(self)
    }
}

#[derive(PartialEq, Eq)]
enum Resolution {
    Event(ApprovalId),
    Response(ApprovalRequestIdentity),
}

/// Read model keyed by the exact approval ID. The host still decides whether
/// a response is authorized. Reattachment can replace the visible set while
/// retaining resolutions already observed on the same source and session.
#[derive(Default)]
pub struct PendingApprovalsV1 {
    pending: VecDeque<ApprovalRequest>,
    deciding: HashMap<ApprovalId, ApprovalResponseAttempt>,
    resolved: VecDeque<Resolution>,
    /// IDs that arrived again with different content. They stay visible but
    /// cannot be answered until they are resolved, expired, discarded or
    /// replaced by a new attachment.
    conflicting: HashSet<ApprovalId>,
}

impl PendingApprovalsV1 {
    /// Returns whether the request was newly added. A known ID keeps its first
    /// content; different content under it only marks the conflict.
    pub fn observe(&mut self, request: ApprovalRequest, now: Timestamp) -> bool {
        if let Some(known) = self.get(&request.id) {
            let same = ApprovalRequestIdentity::from_request(known)
                .is_some_and(|identity| identity.matches(&request));
            if !same {
                self.conflicting.insert(request.id);
            }
            return false;
        }
        if request.is_expired(now) || self.is_resolved(&request) {
            return false;
        }
        self.pending.push_back(request);
        true
    }

    fn is_resolved(&self, request: &ApprovalRequest) -> bool {
        let mut identity = None;
        self.resolved.iter().any(|entry| match entry {
            Resolution::Event(id) => id == &request.id,
            Resolution::Response(confirmed) => {
                confirmed.id() == &request.id
                    && identity
                        .get_or_insert_with(|| ApprovalRequestIdentity::from_request(request))
                        .as_ref()
                        == Some(confirmed)
            }
        })
    }

    /// The oldest request without a conflict, else the oldest one. A blocked
    /// request must not hold back those that can be answered.
    #[must_use]
    pub fn front(&self) -> Option<&ApprovalRequest> {
        self.pending
            .iter()
            .find(|request| !self.is_conflicting(&request.id))
            .or_else(|| self.pending.front())
    }

    /// Number of visible requests, including conflicting ones.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Whether no request is visible.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Whether this visible ID also arrived with different content.
    #[must_use]
    pub fn is_conflicting(&self, id: &ApprovalId) -> bool {
        self.conflicting.contains(id)
    }

    /// Whether any visible request is blocked by a conflict.
    #[must_use]
    pub fn has_conflicts(&self) -> bool {
        !self.conflicting.is_empty()
    }

    #[must_use]
    pub fn get(&self, id: &ApprovalId) -> Option<&ApprovalRequest> {
        self.pending.iter().find(|request| &request.id == id)
    }

    pub fn live(&self, now: Timestamp) -> impl Iterator<Item = &ApprovalRequest> {
        self.pending
            .iter()
            .filter(move |request| !request.is_expired(now))
    }

    pub fn clear_visible(&mut self) {
        self.pending.clear();
        self.deciding.clear();
        self.conflicting.clear();
    }

    pub fn clear_in_flight(&mut self) {
        self.deciding.clear();
    }

    pub fn prune_expired(&mut self, now: Timestamp) -> bool {
        let before = self.pending.len();
        self.pending.retain(|request| {
            let expired = request.is_expired(now);
            if expired {
                self.deciding.remove(&request.id);
                self.conflicting.remove(&request.id);
            }
            !expired
        });
        self.pending.len() != before
    }

    /// Drop malformed or undisplayable local input without claiming a host
    /// resolution.
    pub fn discard(&mut self, id: &ApprovalId) -> bool {
        self.release(id);
        self.conflicting.remove(id);
        let Some(index) = self.pending.iter().position(|request| &request.id == id) else {
            return false;
        };
        self.pending.remove(index);
        true
    }

    pub fn resolve(&mut self, id: &ApprovalId) -> bool {
        self.resolved.retain(
            |entry| !matches!(entry, Resolution::Response(identity) if identity.id() == id),
        );
        self.record_resolution(Resolution::Event(id.clone()));
        self.discard(id)
    }

    /// Retain the acknowledgement across replay, including while its roster
    /// is empty. A different request with the same ID remains actionable.
    pub fn resolve_confirmed(&mut self, identity: ApprovalRequestIdentity) -> bool {
        let removed = self
            .get(identity.id())
            .is_some_and(|request| identity.matches(request))
            && self.discard(identity.id());
        if !self
            .resolved
            .contains(&Resolution::Event(identity.id().clone()))
        {
            self.record_resolution(Resolution::Response(identity));
        }
        removed
    }

    fn record_resolution(&mut self, resolution: Resolution) {
        if !self.resolved.contains(&resolution) {
            if self.resolved.len() == RETAINED_RESOLUTIONS {
                self.resolved.pop_front();
            }
            self.resolved.push_back(resolution);
        }
    }

    pub fn begin_response(
        &mut self,
        id: &ApprovalId,
        decision: ReviewDecision,
        has_payload: bool,
        now: Timestamp,
    ) -> Option<ApprovalResponseAttempt> {
        let request = self.get(id)?;
        if self.is_conflicting(id) {
            return None;
        }
        if !allows_response(request, decision, has_payload, now) {
            return None;
        }
        let Entry::Vacant(slot) = self.deciding.entry(id.clone()) else {
            return None;
        };
        let attempt = ApprovalResponseAttempt(Arc::new(()));
        slot.insert(attempt.clone());
        Some(attempt)
    }

    pub fn release(&mut self, id: &ApprovalId) {
        self.deciding.remove(id);
    }

    pub fn release_attempt(&mut self, id: &ApprovalId, attempt: &ApprovalResponseAttempt) {
        if self
            .deciding
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(&current.0, &attempt.0))
        {
            self.release(id);
        }
    }

    #[must_use]
    pub fn is_deciding(&self, id: &ApprovalId) -> bool {
        self.deciding.contains_key(id)
    }
}

/// For question approval, the answer is part of the decision. An optional
/// reason for an ordinary tool rejection remains separate presentation data.
#[must_use]
pub fn allows_response(
    request: &ApprovalRequest,
    decision: ReviewDecision,
    has_payload: bool,
    now: Timestamp,
) -> bool {
    if request.is_expired(now) || !request.decisions.contains(&decision) {
        return false;
    }
    let question = request.kind.question_arguments().is_some();
    match (question, decision) {
        (false, ReviewDecision::Rejected) => true,
        (true, ReviewDecision::Rejected) => !has_payload,
        _ => has_payload == question,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::ApprovalKind;
    use harw_types::{RiskLevel, TurnId, WorkId};

    fn request(id: &str, question: bool) -> ApprovalRequest {
        let requested_at = Timestamp::UNIX_EPOCH;
        ApprovalRequest {
            id: ApprovalId::from_str(id),
            work_id: WorkId::new(),
            kind: ApprovalKind::DynamicTool {
                turn_id: TurnId::new(),
                tool_name: if question { "ask_user" } else { "fs.write" }.into(),
                arguments: serde_json::json!({}),
            },
            summary: "review".into(),
            risk: RiskLevel::Low,
            requested_at,
            timeout_at: ApprovalRequest::default_timeout_at(requested_at),
            decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
        }
    }

    #[test]
    fn resolutions_survive_replay_on_the_same_source() {
        let mut pending = PendingApprovalsV1::default();
        let first = request("first", false);
        let second = request("second", false);
        let now = first.requested_at;
        assert!(!pending.resolve(&first.id));
        assert!(!pending.observe(first.clone(), now));
        assert!(pending.observe(second.clone(), now));
        assert!(!pending.observe(second.clone(), now));
        pending.clear_visible();
        assert!(!pending.observe(first, now));
        assert!(pending.observe(second, now));
    }

    #[test]
    fn response_in_flight_reserves_only_its_exact_question() {
        let mut pending = PendingApprovalsV1::default();
        let first = request("first", true);
        let second = request("second", true);
        let now = first.requested_at;
        assert!(pending.observe(first.clone(), now));
        assert!(pending.observe(second.clone(), now));
        assert!(
            pending
                .begin_response(&first.id, ReviewDecision::Approved, false, now)
                .is_none()
        );
        let old = pending
            .begin_response(&first.id, ReviewDecision::Approved, true, now)
            .expect("first response");
        pending.release(&second.id);
        assert!(pending.is_deciding(&first.id));
        pending.clear_in_flight();
        let retry = pending
            .begin_response(&first.id, ReviewDecision::Approved, true, now)
            .expect("retry");
        pending.release_attempt(&first.id, &old);
        assert!(pending.is_deciding(&first.id));
        pending.release_attempt(&first.id, &retry);
        assert!(!pending.is_deciding(&first.id));
        assert!(pending.resolve(&first.id));
        assert!(
            pending
                .begin_response(&second.id, ReviewDecision::Rejected, false, now)
                .is_some()
        );
    }

    #[test]
    fn response_receipt_skips_only_the_exact_request_during_replay() {
        let mut pending = PendingApprovalsV1::default();
        let request = request("first", true);
        let now = request.requested_at;
        let identity = ApprovalRequestIdentity::from_request(&request).expect("request identity");
        assert!(pending.observe(request.clone(), now));
        pending.clear_visible();
        assert!(!pending.resolve_confirmed(identity.clone()));
        assert!(!pending.observe(request.clone(), now));

        let mut replacement = request.clone();
        replacement.summary = "replacement".into();
        assert!(pending.observe(replacement, now));
        assert!(!pending.resolve_confirmed(identity));
        assert_eq!(
            pending.front().map(|request| request.summary.as_str()),
            Some("replacement")
        );
        assert!(pending.resolve(&request.id));
        assert!(!pending.observe(request, now));
    }

    #[test]
    fn a_conflict_blocks_only_its_own_request() {
        let mut pending = PendingApprovalsV1::default();
        let first = request("first", false);
        let second = request("second", false);
        let now = first.requested_at;
        let mut changed = first.clone();
        changed.summary = "changed".into();
        assert!(pending.observe(first.clone(), now));
        assert!(!pending.has_conflicts());
        assert!(!pending.observe(changed, now));
        assert!(pending.is_conflicting(&first.id));
        assert_eq!(
            pending
                .get(&first.id)
                .map(|request| request.summary.as_str()),
            Some("review")
        );
        assert!(
            pending
                .begin_response(&first.id, ReviewDecision::Approved, false, now)
                .is_none()
        );
        assert!(!pending.observe(first.clone(), now));
        assert!(pending.is_conflicting(&first.id));

        assert!(pending.observe(second.clone(), now));
        assert_eq!(pending.len(), 2);
        assert_eq!(pending.live(now).count(), 2);
        assert_eq!(pending.front().map(|request| &request.id), Some(&second.id));
        assert!(pending.resolve(&second.id));
        assert_eq!(pending.front().map(|request| &request.id), Some(&first.id));
    }

    #[test]
    fn a_conflict_ends_with_its_request_or_its_attachment() {
        let mut pending = PendingApprovalsV1::default();
        let first = request("first", false);
        let now = first.requested_at;
        let mut changed = first.clone();
        changed.summary = "changed".into();

        assert!(pending.observe(first.clone(), now));
        assert!(!pending.observe(changed.clone(), now));
        pending.clear_visible();
        assert!(!pending.has_conflicts());
        assert!(pending.observe(first.clone(), now));
        let attempt = pending
            .begin_response(&first.id, ReviewDecision::Approved, false, now)
            .expect("answerable after a new attachment");
        pending.release_attempt(&first.id, &attempt);

        assert!(!pending.observe(changed.clone(), now));
        assert!(pending.has_conflicts());
        assert!(pending.prune_expired(first.timeout_at));
        assert!(!pending.has_conflicts() && pending.is_empty());

        assert!(pending.observe(first.clone(), now));
        assert!(!pending.observe(changed, now));
        assert!(pending.resolve(&first.id));
        assert!(!pending.has_conflicts());
    }

    #[test]
    fn a_conflict_during_a_response_keeps_the_attempt_and_blocks_the_next() {
        let mut pending = PendingApprovalsV1::default();
        let first = request("first", false);
        let now = first.requested_at;
        assert!(pending.observe(first.clone(), now));
        let attempt = pending
            .begin_response(&first.id, ReviewDecision::Approved, false, now)
            .expect("first response");
        let mut changed = first.clone();
        changed.summary = "changed".into();
        assert!(!pending.observe(changed, now));
        assert!(pending.is_deciding(&first.id));
        pending.release_attempt(&first.id, &attempt);
        assert!(!pending.is_deciding(&first.id));
        assert!(
            pending
                .begin_response(&first.id, ReviewDecision::Approved, false, now)
                .is_none()
        );
    }

    #[test]
    fn only_ordinary_rejection_admits_an_optional_reason() {
        let permission = request("permission", false);
        let question = request("question", true);
        let now = permission.requested_at;
        assert!(allows_response(
            &permission,
            ReviewDecision::Rejected,
            true,
            now
        ));
        assert!(allows_response(
            &permission,
            ReviewDecision::Rejected,
            false,
            now
        ));
        assert!(!allows_response(
            &permission,
            ReviewDecision::Approved,
            true,
            now
        ));
        assert!(allows_response(
            &question,
            ReviewDecision::Approved,
            true,
            now
        ));
        assert!(!allows_response(
            &question,
            ReviewDecision::Rejected,
            true,
            now
        ));
        assert!(!allows_response(
            &permission,
            ReviewDecision::Rejected,
            true,
            permission.timeout_at,
        ));

        let mut pending = PendingApprovalsV1::default();
        assert!(pending.observe(permission.clone(), now));
        assert!(
            pending
                .begin_response(&permission.id, ReviewDecision::Rejected, true, now)
                .is_some()
        );
    }
}
