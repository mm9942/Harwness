//! An in-process join only. The detached worker has neither the driver's
//! original control nor the borrowed running session. No factory is installed.
use super::*;
use harw_core::turn_loop::work_turn::WorkTurn;
use harw_job_runtime::JobClaim;
use harw_ops::work_driver::ApprovedWork;
use harw_session_driver::CoreTurnDriver;
use std::sync::Arc;

/// A live association. The host still decides separately whether advice is
/// enabled. Keep the normal WorkDriver path on any missing evidence.
pub struct HostedTurnOwner<'a> {
    driver: &'a CoreTurnDriver,
    session: &'a AgentSession,
    handle: &'a TurnHandle,
    jobs: &'a JobStore,
    claim: &'a JobClaim,
    work: Arc<WorkTurn>,
}

impl<'a> HostedTurnOwner<'a> {
    /// Observe an existing claim without claiming, renewing or changing it.
    #[must_use]
    pub fn from_claim(
        driver: &'a CoreTurnDriver,
        session: &'a AgentSession,
        handle: &'a TurnHandle,
        jobs: &'a JobStore,
        claim: &'a JobClaim,
    ) -> Option<Self> {
        let work = driver.current_work(session, handle)?;
        let owner = Self {
            driver,
            session,
            handle,
            jobs,
            claim,
            work,
        };
        owner.current()?;
        Some(owner)
    }

    /// Explicit opt-in from an independently authorized in-process loader.
    ///
    /// # Errors
    /// Refuses absent advice or a stale association.
    pub fn bind(
        &self,
        factory: Option<CompiledWorkFactory>,
    ) -> Result<NativeTurnClaim<'_>, WorkRefusal> {
        NativeTurnClaim::bind(self, self.jobs, &self.claim.token, factory)
    }

    fn current_control(&self) -> Option<()> {
        Arc::ptr_eq(
            &self.work,
            &self.driver.current_work(self.session, self.handle)?,
        )
        .then_some(())
    }
}

impl TurnOwner for HostedTurnOwner<'_> {
    fn admits_session(&self, session: &AgentSession) -> bool {
        std::ptr::eq(self.session, session)
    }
    fn take_advice(&self, jobs: &JobStore) -> bool {
        std::ptr::eq(self.jobs, jobs) && self.work.take_advice()
    }

    fn current(&self) -> Option<TurnBinding> {
        self.current_control()?;
        let (work, owner_generation, revision, expires_at) =
            self.work.observation::<ApprovedWork>()?;
        if !work.owns_store(self.jobs) {
            return None;
        }
        let (goal, plan) = work.latest()?;
        let row = work.claimed(self.claim)?;
        let lease = self.claim.token.endpoint_commitment();
        let mut bytes = b"harw/hosted-work/turn/v1\0".to_vec();
        serde_json::to_writer(
            &mut bytes,
            &(
                &self.handle.session_id,
                &self.handle.turn_id,
                &row.scope,
                &row.job.id,
                owner_generation,
                lease,
            ),
        )
        .ok()?;
        let admission =
            ContextAdmission::new(ContentDigest::of(&bytes), self.session, self.handle)?;
        bytes.extend_from_slice(&revision.get().to_be_bytes());
        let binding = TurnBinding {
            admission,
            work_id: row.job.id,
            scope: row.scope,
            lease,
            attempt: NonZeroU32::new(row.job.attempts.checked_add(1)?)?,
            job_revision: NonZeroU64::new(row.revision)?,
            goal_id: goal.id,
            goal_revision: NonZeroU64::new(goal.revision)?,
            plan: AdmittedPlanBaseline::capture(&plan).ok()?,
            expires_at,
            owner_generation,
            turn_revision: ContentDigest::of(&bytes),
        };
        self.current_control()?;
        binding.live_job(self.jobs, &self.claim.token)?;
        Some(binding)
    }

    fn latest(&self) -> Option<(Goal, Plan)> {
        self.current_control()?;
        let (work, ..) = self.work.observation::<ApprovedWork>()?;
        let pair = work.latest()?;
        work.claimed(self.claim)?;
        self.current_control()?;
        Some(pair)
    }
}
