use super::*;

// Small private control file, unrelated to network health. The supervisor
// checks it synchronously again at each irreversible transition.
pub(in crate::onion_rollover) const TICK: Duration = Duration::from_millis(500);

pub(in crate::onion_rollover) async fn interrupted(
    operator: Option<&Operator>,
    abortable: bool,
) -> Result<()> {
    let Some(operator) = operator else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(TICK).await;
        let guard = operator.lock()?;
        if guard.state.emergency || (abortable && guard.state.abort_requested) {
            return Ok(());
        }
    }
}

/// A recovered publisher has no old supervisor to stop. Keep servicing
/// receipts while the signed deadline and missing approvals are outstanding.
/// A live rotation must instead confirm predecessor teardown and promotion.
pub(in crate::onion_rollover) struct ResumedRetirement<'a> {
    operator: Option<&'a Operator>,
    timer: tokio::time::Interval,
}

impl<'a> ResumedRetirement<'a> {
    pub(in crate::onion_rollover) fn new(operator: Option<&'a Operator>, active: u64) -> Self {
        let mut timer = tokio::time::interval(TICK);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            operator: operator.filter(|op| op.generation() == active),
            timer,
        }
    }

    pub(in crate::onion_rollover) async fn tick(&mut self) {
        let Some(operator) = self.operator else {
            return std::future::pending().await;
        };
        loop {
            self.timer.tick().await;
            // Only project the private mailbox here. Reverify the signed
            // journal at a transition, not on every tick of a long drain.
            let (Ok(guard), Ok(now)) = (operator.lock(), now_ms()) else {
                return;
            };
            let mut projected = guard.snapshot();
            if projected.retirement_ready(now) || projected.phase != guard.state.phase {
                return;
            }
        }
    }

    pub(in crate::onion_rollover) fn advance(&mut self, journal: &Journal) -> Result<()> {
        if let Some(operator) = self.operator
            && operator.retirement(&journal.current()?, true)?
        {
            self.operator = None;
        }
        Ok(())
    }
}

impl Operator {
    /// Show failed exports in the operator status. Writes only on a change.
    pub(in crate::onion_rollover) fn exports(&self, pending: Option<String>) -> Result<()> {
        let mut guard = self.lock()?;
        if guard.state.pending_exports != pending {
            guard.state.pending_exports = pending;
            guard.save()?;
        }
        Ok(())
    }

    pub(in crate::onion_rollover) async fn wait_until_ready(&self) -> Result<()> {
        loop {
            let time = now_ms()?;
            {
                let guard = self.lock()?;
                if guard.state.emergency || guard.state.abort_requested {
                    return Err("supervised preparation cancelled");
                }
                if let Some(start) = guard.state.not_before_ms {
                    if time >= start.saturating_add(guard.state.offer_lifetime_ms) {
                        return Err("supervised preparation window expired");
                    }
                    if !guard.state.paused && time >= start {
                        return Ok(());
                    }
                }
            }
            tokio::time::sleep(TICK).await;
        }
    }

    // A public descriptor is still probe-only. Keep its signed offer
    // private during a pause, even if the self-dial has already succeeded.
    pub(in crate::onion_rollover) async fn offer(&self, offer: &SignedOffer) -> Result<Lease<'_>> {
        loop {
            {
                let mut guard = self.lock()?;
                if guard.state.emergency
                    || guard.state.abort_requested
                    || guard.state.phase != Phase::Proving
                    || guard.state.generation != offer.offer.candidate.generation
                    || guard.state.offer_expires_ms != Some(offer.offer.expires_at_ms)
                    || !offer.offer.is_live(now_ms()?)
                {
                    return Err("supervised offer was withdrawn or expired");
                }
                if !guard.state.paused {
                    guard.state.phase = Phase::Offered;
                    guard.save()?;
                    return Ok(guard);
                }
            }
            tokio::time::sleep(TICK).await;
        }
    }

    pub(in crate::onion_rollover) fn record(&self, phase: Phase, view: &View) -> Result<()> {
        let mut guard = self.lock()?;
        guard.state.observe(view);
        if phase == Phase::Staged && !guard.state.stage_current(now_ms()?) {
            return Err(
                "supervised candidate proof expired before all required participants staged",
            );
        }
        guard.state.phase = phase;
        if guard.state != guard.snapshot() {
            guard.save()?;
        }
        Ok(())
    }

    pub(in crate::onion_rollover) fn update(&self, view: &View) -> Result<()> {
        let mut guard = self.lock()?;
        guard.state.observe(view);
        if guard.state != guard.snapshot() {
            guard.save()?;
        }
        Ok(())
    }

    pub(in crate::onion_rollover) fn commit_gate(&self) -> Result<Option<Lease<'_>>> {
        let guard = self.lock()?;
        if guard.state.emergency || guard.state.abort_requested {
            return Err("supervised decision was withdrawn");
        }
        let now = now_ms()?;
        if !guard.state.stage_current(now) {
            return Err("supervised candidate stage expired");
        }
        if !guard.state.commit_requested
            || guard.state.paused
            || guard.state.phase != Phase::Staged
            || guard
                .state
                .offer_expires_ms
                .is_none_or(|expires| now >= expires)
        {
            return Ok(None);
        }
        Ok(Some(guard))
    }

    pub(in crate::onion_rollover) fn commit_sequence(&self) -> Result<Option<u64>> {
        Ok(self.commit_gate()?.map(|guard| guard.state.seq))
    }

    pub(in crate::onion_rollover) fn commit_current(&self, seq: u64) -> Result<Lease<'_>> {
        self.commit_gate()?
            .filter(|guard| guard.state.seq == seq)
            .ok_or("operator consent changed during proof verification")
    }

    pub(in crate::onion_rollover) fn recipients(&self, counts: (u16, u16, u16)) -> Result<()> {
        let mut guard = self.lock()?;
        if counts.0 == u16::MAX || counts.1 > counts.0 || counts.2 > counts.1 {
            return Err("invalid recipient status");
        }
        if guard.state.additional != counts {
            guard.state.additional = counts;
            guard.save()?;
        }
        Ok(())
    }

    pub(in crate::onion_rollover) fn may_retire(&self, view: &View) -> Result<bool> {
        self.retirement(view, false)
    }

    fn retirement(&self, view: &View, resumed: bool) -> Result<bool> {
        let mut guard = self.lock()?;
        guard.state.observe(view);
        if guard.state.generation != self.plan.generation {
            return Err("supervised retirement generation changed");
        }
        let ready = guard.state.retirement_ready(now_ms()?);
        if ready && resumed {
            guard.state.phase = Phase::Retired;
        }
        if guard.state != guard.snapshot() {
            guard.save()?;
        }
        Ok(ready)
    }

    pub(in crate::onion_rollover) fn emergency(&self) -> Result<bool> {
        Ok(self.lock()?.state.emergency)
    }

    pub(in crate::onion_rollover) fn finish(
        &self,
        journal: &Journal,
        stopping: bool,
    ) -> Result<()> {
        let mut guard = self.lock()?;
        if guard.state.emergency {
            // Withdrawal remains possible when a journal write is uncertain.
            // It must never permit a new publisher to resume the old scope.
            if guard.state.phase != Phase::Withdrawn {
                journal.withdraw()?;
                guard.state.phase = Phase::Withdrawn;
            }
        } else {
            let view = journal.current()?;
            guard.state.observe(&view);
            guard.state.settle(stopping, view.pending.is_some());
        }
        if guard.state != guard.snapshot() {
            guard.save()?;
        }
        Ok(())
    }
}

impl State {
    pub(super) fn retirement_ready(&mut self, now: u64) -> bool {
        if self.emergency || self.active_generation != self.generation {
            return false;
        }
        if self.drain_until_ms.is_none_or(|until| now < until) {
            self.phase = Phase::Draining;
            return false;
        }
        if self.forced_retirement || (self.confirmed && self.additional.0 == self.additional.2) {
            return true;
        }
        self.phase = Phase::AwaitingRetirement;
        false
    }

    pub(super) fn stage_current(&self, now: u64) -> bool {
        !self.staged || self.stage_until_ms.is_some_and(|until| now <= until)
    }

    fn settle(&mut self, stopping: bool, pending: bool) {
        if self.active_generation >= self.generation {
            // A signed Commit is irreversible even when later teardown
            // fails. Recovery only opens that active publication.
            self.commit_requested = false;
            return;
        }
        if pending {
            self.phase = Phase::Interrupted;
        } else if self.abort_requested
            || !stopping
            || !matches!(self.phase, Phase::Ready | Phase::Scheduled)
        {
            self.phase = Phase::Aborted;
        }
        self.commit_requested = false;
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::state;
    use super::*;

    #[test]
    fn restarted_commit_honors_the_signed_deadline_and_every_required_ack() {
        for plane in [RolloverPlane::Client, RolloverPlane::Internal] {
            let mut active = state();
            active.plane = plane;
            active.active_generation = active.generation;
            active.staged = true;
            active.drain_until_ms = Some(500);
            if plane == RolloverPlane::Client {
                active.additional = (2, 2, 1);
            }
            assert!(!active.retirement_ready(499));
            assert!(active.phase == Phase::Draining);
            let mut forced = active.clone();
            forced.forced_retirement = true;
            assert!(!forced.retirement_ready(499));
            assert!(forced.retirement_ready(500));
            assert!(!active.retirement_ready(500));
            assert!(active.phase == Phase::AwaitingRetirement);
            active.confirmed = true;
            if plane == RolloverPlane::Client {
                assert!(!active.retirement_ready(501));
                active.additional.2 = 2;
            }
            assert!(active.retirement_ready(502));
            active.emergency = true;
            assert!(!active.retirement_ready(503));
        }
    }

    #[test]
    fn subsequent_plan_cannot_replace_an_unresolved_commit()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let directory = Directory(PrivateDirectory::open(root.path())?);
        let _lease = directory.acquire()?;
        let mut active = state();
        active.active_generation = active.generation;
        active.phase = Phase::AwaitingRetirement;
        active.drain_until_ms = Some(1);
        active.confirmed = true;
        active.additional = (1, 1, 0);
        directory.initialize(active.clone())?;
        let mut next = state();
        next.active_generation = active.generation;
        next.generation += 1;
        assert!(directory.initialize(next.clone()).is_err());
        // Older versions reported Retired on every restart, even without
        // a required confirmation or the operator's explicit approval.
        active.phase = Phase::Retired;
        directory.initialize(active.clone())?;
        assert!(directory.initialize(next.clone()).is_err());
        active.additional.2 = 1;
        directory.initialize(active)?;
        directory.initialize(next)?;
        Ok(())
    }

    #[test]
    fn only_a_clean_stop_before_reservation_preserves_the_schedule() {
        let mut pending = state();
        pending.phase = Phase::Scheduled;
        pending.not_before_ms = Some(4321);
        pending.settle(true, false);
        assert!(pending.phase == Phase::Scheduled);
        let mut cancelled = pending.clone();
        cancelled.abort_requested = true;
        cancelled.settle(true, false);
        assert!(cancelled.phase == Phase::Aborted);
        let mut expired = pending.clone();
        expired.settle(false, false);
        assert!(expired.phase == Phase::Aborted);
        pending.phase = Phase::Staged;
        pending.commit_requested = true;
        pending.settle(true, true);
        assert!(pending.phase == Phase::Interrupted && !pending.commit_requested);
    }
}
