//! Presentation-time freshness for a single authenticated read. Every
//! interval starts before the RPC on the same connection. No client wall
//! clock, new network visit or authority is involved.

use std::time::{Duration, Instant};

use harw_protocol::dod::MAX_CONTAINMENT_AGE_SECS;
use harw_types::{dod_audit::MAX_TIMED_HOLD_AGE_SECS, dod_health::MAX_HEALTH_AGE_SECS};

use super::{DodDefenseAuditState, DodSnapshot, LiveContainment};
use crate::dod::MAX_VIEW_AGE;

impl DodSnapshot {
    pub(in crate::dod) fn bind_observation(
        &mut self,
        started: Instant,
        retirement: harw_session_remote::ConnectCancellation,
    ) {
        self.assignment_start = started;
        if let Some(inbox) = &mut self.inbox {
            for question in &mut inbox.questions {
                question.received = started;
                question.retirement = retirement.clone();
            }
        }
        self.retirement = retirement;
    }

    /// Retirement belongs to this exact authenticated visit, including
    /// snapshots retained after a client closes or switches endpoint.
    #[must_use]
    pub fn visit_retired(&self) -> bool {
        self.retirement.is_cancelled()
    }

    fn elapsed_at(&self, stamp: i64) -> Option<Duration> {
        (stamp >= 0 && stamp <= self.as_of_unix && !self.visit_retired()).then(|| {
            Duration::from_secs(self.as_of_unix.abs_diff(stamp))
                .saturating_add(self.assignment_start.elapsed())
        })
    }

    /// The original sensor publication has its own freshness budget. A
    /// redirected source or an unavailable timestamp has no current status.
    #[must_use]
    pub fn current_health_stale(&self) -> Option<bool> {
        if !self.verified_source || !self.installed || self.health != "readable" {
            return None;
        }
        let age = self.elapsed_at(self.health_written_unix.filter(|at| *at > 0)?)?;
        Some(self.health_stale? || age > Duration::from_secs(MAX_HEALTH_AGE_SECS))
    }

    /// The Escalator journal describes past effects even when freshly read.
    /// A retired visit can no longer disclose that journal through this API.
    #[must_use]
    pub fn current_defense_audit_state(&self) -> DodDefenseAuditState {
        if self.visit_retired() {
            return DodDefenseAuditState::Missing;
        }
        if self.defense_audit_state != DodDefenseAuditState::Verified {
            return self.defense_audit_state;
        }
        match self.defense_audit.as_ref().and_then(|report| {
            report
                .validate_at(self.as_of_unix)
                .then(|| self.elapsed_at(report.written_unix))?
        }) {
            Some(age) if age <= MAX_VIEW_AGE => DodDefenseAuditState::Verified,
            Some(_) => DodDefenseAuditState::Stale,
            None => DodDefenseAuditState::Invalid,
        }
    }

    /// Return the selected occurrence's current observations only. Network
    /// readback and the independent timer can expire before the kernel sample.
    /// Expiry does not establish a successful release.
    #[must_use]
    pub fn current_containment(&self, index: usize) -> Option<LiveContainment> {
        if !self.verified_source || !self.installed {
            return None;
        }
        let row = self.findings.get(index)?;
        let mut sample = row.containment.clone()?;
        let limit = Duration::from_secs(MAX_CONTAINMENT_AGE_SECS);
        if self.elapsed_at(sample.observed_unix)? > limit {
            return None;
        }
        if sample
            .network_observed_unix
            .and_then(|stamp| self.elapsed_at(stamp))
            .is_none_or(|age| age > limit)
        {
            sample.network_ingress = None;
            sample.network_egress = None;
            sample.network_observed_unix = None;
            sample.network_generation = None;
        }
        let valid_timer = sample
            .warden_hold_checked_unix
            .zip(sample.warden_thaw_at_unix)
            .is_some_and(|(stamp, deadline)| {
                deadline > self.as_of_unix
                    && self.assignment_start.elapsed()
                        < Duration::from_secs(deadline.abs_diff(self.as_of_unix))
                    && self
                        .elapsed_at(stamp)
                        .is_some_and(|age| age <= Duration::from_secs(MAX_TIMED_HOLD_AGE_SECS))
            });
        if !valid_timer {
            sample.warden_hold_checked_unix = None;
            sample.warden_thaw_at_unix = None;
        }
        (!self.visit_retired()).then_some(sample)
    }

    /// A visible page never substitutes for the operator's fresh grant and
    /// ticket checks during answer preparation and delivery.
    #[must_use]
    pub fn current_inbox(&self) -> bool {
        self.inbox.as_ref().is_some_and(|page| {
            page.current
                && page.as_of_unix > 0
                && self.as_of_unix > 0
                && Duration::from_secs(self.as_of_unix.abs_diff(page.as_of_unix))
                    .saturating_add(self.assignment_start.elapsed())
                    < MAX_VIEW_AGE
        }) && self.current_health_stale() == Some(false)
            && !self.visit_retired()
    }

    /// Whether this exact question may still be offered for human review.
    #[must_use]
    pub fn current_answer_available(&self, index: usize) -> bool {
        self.current_inbox()
            && self
                .inbox
                .as_ref()
                .and_then(|page| page.questions.get(index))
                .is_some_and(|question| {
                    let expires = question.expires_unix();
                    question.answer_available()
                        && expires > self.as_of_unix
                        && self.assignment_start.elapsed()
                            < Duration::from_secs(expires.abs_diff(self.as_of_unix))
                })
    }
}
