//! An in-process join only. The detached worker has neither the driver's
//! original control nor the borrowed running session. No factory is installed.
pub mod relations;
#[cfg(all(unix,any(feature="native-local-goal-history",feature="native-local-plan-history")))]
pub mod history;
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
    issued: &'a harw_session_store::job_store::IssuedWorkerClaim,
    work: Arc<WorkTurn>,
    embedded: Option<harw_agent_artifact::ArtifactDigest>,
}

/// Purpose-specific correlation only. Selection neither spends the
/// one-shot review nor reserves compute, starts inference, or exports data.
#[cfg(feature="native-command-evidence")]
#[derive(Clone,PartialEq,Eq)]
pub struct CommandEvidenceSelection {
    bound:TurnBinding,
    product:crate::native_advisory::AdviceOwnerPin,
    coverage:ContentDigest,
}

impl<'a> HostedTurnOwner<'a> {
    /// Observe an existing actually issued worker claim without claiming,
    /// renewing or changing it. The serialized JobClaim alone is not
    /// sufficient, even if its fields exactly match the durable current row.
    ///
    /// ```compile_fail
    /// use harw_cli::native_work_claim::turn::HostedTurnOwner;
    /// fn cannot_join_raw<'a>(
    ///     driver:&'a harw_session_driver::CoreTurnDriver,
    ///     session:&'a harw_core::session::AgentSession,
    ///     handle:&'a harw_core::session::TurnHandle,
    ///     jobs:&'a harw_session_store::JobStore,
    ///     raw:&'a harw_job_runtime::JobClaim,
    /// )->Option<HostedTurnOwner<'a>> {
    ///     HostedTurnOwner::from_claim(driver,session,handle,jobs,raw)
    /// }
    /// ```
    #[must_use]
    pub fn from_claim(
        driver: &'a CoreTurnDriver,
        session: &'a AgentSession,
        handle: &'a TurnHandle,
        jobs: &'a JobStore,
        issued: &'a harw_session_store::job_store::IssuedWorkerClaim,
    ) -> Option<Self> {
        let claim=issued.claim_for(jobs)?;
        let work = driver.current_work(session, handle)?;
        if session.native_turn_abort_probe(handle)?() { return None; }
        let owner = Self {
            driver,
            session,
            handle,
            jobs,
            claim,
            issued,
            work,
            embedded: None,
        };
        owner.current_control()?;
        let (source, ..) = owner.work.observation::<ApprovedWork>(session,handle)?;
        if !source.owns_store(jobs) { return None; }
        // Capture at revision 1 only. A host may drop this borrow while it
        // verifies commands. The pin remains with the same live control.
        if source.claimed(issued).is_some() && owner.approval().is_some() {
            source.pin_first_claim(issued)?;
        }
        owner.current()?;
        Some(owner)
    }

    /// A compiled local host has no process-global UIA. Bind its verified
    /// executable snapshot to the actual originating session before admission.
    pub(crate) fn for_embedded(mut self, embedded: &crate::embedded_uia::EmbeddedUia) -> Option<Self> {
        let snapshot = harw_agent_dsl::executable::ExecutableAgentIr::from(&embedded.ir).snapshot_id();
        if self.session.executable_snapshot_id() != Some(&snapshot)
            || crate::embedded_uia::embedded_uia()
                .is_some_and(|existing| existing.artifact.digest() != embedded.artifact.digest())
        {
            return None;
        }
        self.embedded = Some(embedded.artifact.digest());
        Some(self)
    }

    /// Explicit opt-in from an independently authorized in-process loader.
    ///
    /// # Errors
    /// Refuses absent advice or a stale association.
    pub fn bind(
        &self,
        product: Option<LinkedWorkProduct>,
    ) -> Result<NativeTurnClaim<'_>, WorkRefusal> {
        NativeTurnClaim::bind(self, self.jobs, &self.claim.token, product)
    }

    /// Consume a linked product only on this live, in-process owner. Do
    /// not retry a refused assisted decision via the detached worker.
    ///
    /// # Errors
    /// A stale grant, wrong embedded artifact or invalid model fails closed.
    pub fn step_linked(
        &self,
        product: LinkedWorkProduct,
        input: &WorkDriveInput<'_>,
        plan: &Plan,
    ) -> Result<(WorkDrivePlan, Option<NativeWorkAdvice>), WorkRefusal> {
        let turn = self.bind(Some(product))?;
        let pending = turn.step_pending(self.session, self.handle, input, plan)?;
        let abort = pending.abort.clone();
        let result = pending.readback(self.session, self.handle, input, plan);
        turn.stop().map_err(WorkRefusal::Model)?;
        let output = result?;
        // Destruction may block. Never hand a result back after a change
        // of owner, approval, job, goal, plan or runtime availability.
        if abort() || self.current().as_ref() != Some(&turn.bound)
            || self.artifact() != Some(product.owner)
            || !turn.matches_job(input, plan)
        {
            return Err(WorkRefusal::Stale);
        }
        product.check_live().map_err(WorkRefusal::Model)?;
        Ok(output)
    }

    /// Actual current in-process WorkDriver owner can obtain the separately
    /// retained, deterministic evidence projection. This is stronger than
    /// journal history alone and is not an approval to invoke a model.
    pub fn retained_command_evidence(&self)
        ->Option<harw_ops::work_driver::observations::RetainedWorkProjection> {
        let binding=self.current()?;
        let (goal,plan)=self.latest()?;
        let row=binding.live_job(self.jobs,&self.claim.token)?;
        let sandbox=&self.session.spawn_context()?.sandbox;
        let evidence=harw_ops::work_driver::observations::claimed_retained_expectations(
            self.jobs,&row,&self.claim.token,&goal,&plan,sandbox)?;
        if self.current().as_ref()!=Some(&binding)
            || binding.live_job(self.jobs,&self.claim.token).as_ref()!=Some(&row) {
            return None;
        }
        self.current_control()?;
        Some(evidence)
    }

    /// Independent command-evidence strand, with missing/partial coverage
    /// distinct from verified observations and from prior Goal revisions.
    /// This read does not authorize or start a model.
    pub fn command_evidence_coverage(&self)
        ->Option<harw_ops::work_driver::observations::RetainedCommandCoverage> {
        let binding=self.current()?;
        let (goal,plan)=self.latest()?;
        let row=binding.live_job(self.jobs,&self.claim.token)?;
        let sandbox=&self.session.spawn_context()?.sandbox;
        let coverage=harw_ops::work_driver::observations::claimed_command_coverage(
            self.jobs,&row,&self.claim.token,&goal,&plan,sandbox)?;
        if self.current().as_ref()!=Some(&binding)
            || binding.live_job(self.jobs,&self.claim.token).as_ref()!=Some(&row) {
            return None;
        }
        let (live_goal,live_plan)=self.latest()?;
        if serde_json::to_vec(&live_goal).ok()?!=serde_json::to_vec(&goal).ok()?
            || AdmittedPlanBaseline::capture(&live_plan).ok()?!=AdmittedPlanBaseline::capture(&plan).ok()?
            || self.current().as_ref()!=Some(&binding) {
            return None;
        }
        self.current_control()?;
        Some(coverage)
    }

    /// Re-read the exact original human encoding request, independently
    /// linked product, complete claim/control and live coverage. Nothing
    /// is spent or executed here. A real runtime reservation must still
    /// be admitted before the one-shot review can be consumed.
    #[cfg(feature="native-command-evidence")]
    pub fn select_command_evidence(&self,product:&crate::native_advisory::LinkedAdvice<
        harw_native_model_bridge::work_state::command_evidence_cpu::CommandEvidenceCpu>)
        ->Option<CommandEvidenceSelection> {
        use harw_agent_compiler::model_pack::advisory_pack::Purpose;
        if product.purpose()!=Purpose::CommandEvidenceEncoding || self.artifact()!=Some(product.owner()) {
            return None;
        }
        let bound=self.current()?;
        let permits=|| self.approval().is_some_and(|grant| grant.permits_encoding(
            product.owner().as_bytes(),product.release().as_bytes(),
            product.partition().as_bytes(),bound.job_revision.get()));
        if !permits() { return None; }
        let coverage=self.command_evidence_coverage()?;
        if coverage.input().rows().is_empty() || !permits()
            || self.artifact()!=Some(product.owner()) || self.current().as_ref()!=Some(&bound) {
            return None;
        }
        Some(CommandEvidenceSelection { bound,product:product.owner_pin(),coverage:coverage.digest() })
    }

    #[cfg(feature="native-command-evidence")]
    pub fn command_evidence_selection_current(&self,selection:&CommandEvidenceSelection,
        product:&crate::native_advisory::LinkedAdvice<
            harw_native_model_bridge::work_state::command_evidence_cpu::CommandEvidenceCpu>)->bool {
        self.select_command_evidence(product).as_ref()==Some(selection)
    }

    /// Execute only an explicitly selected encoding on the caller's
    /// isolated local runtime. A real driver-owned permit remains held
    /// until all model cleanup and final source checks finish. No provider
    /// request, model-selected grant, action, learning or persistence.
    #[cfg(feature="native-command-evidence")]
    pub fn encode_selected_command_evidence(&self,selection:&CommandEvidenceSelection,
        product:&crate::native_advisory::LinkedAdvice<
            harw_native_model_bridge::work_state::command_evidence_cpu::CommandEvidenceCpu>)
        ->Result<harw_native_model_bridge::work_state::command_evidence_cpu::CommandEvidenceEmbeddings,WorkRefusal> {
        use harw_native_model::NativeModel;
        use harw_session_driver::bridge::ReservationRefusal;
        use std::{sync::Arc,time::{Duration,Instant}};
        let binding=&selection.bound;
        if product.owner_pin()!=selection.product
            || self.current().as_ref()!=Some(binding)
            || self.artifact()!=Some(product.owner()) {
            return Err(WorkRefusal::Stale);
        }
        let spec=product.command_budget().ok_or(WorkRefusal::Denied)?;
        let budget=harw_session_driver::bridge::CommandEvidenceBudget::new(
            std::num::NonZeroUsize::new(usize::from(spec.slots)).ok_or(WorkRefusal::Denied)?,
            Duration::from_millis(u64::from(spec.max_millis))).ok_or(WorkRefusal::Denied)?;
        let reservation=self.driver.reserve_command_evidence(self.session,self.handle,&self.work,
            product.owner().as_bytes(),product.release().as_bytes(),product.partition().as_bytes(),
            binding.job_revision.get(),budget).map_err(|why|match why {
                ReservationRefusal::Disabled=>WorkRefusal::Model(Error::Disabled),
                ReservationRefusal::Busy=>WorkRefusal::Model(Error::Busy),
                ReservationRefusal::Stale=>WorkRefusal::Stale,
            })?;
        let started=Instant::now();
        let now=Timestamp::now();
        let row=binding.live_job(self.jobs,&self.claim.token).ok_or(WorkRefusal::Stale)?;
        let lease=row.lease.as_ref().ok_or(WorkRefusal::Stale)?;
        let expires=binding.expires_at.min(lease.expires_at);
        let allowed=Duration::try_from(expires.duration_since(now)).map_err(|_|WorkRefusal::Stale)?
            .min(harw_ops::work_driver::remaining_wall_at(&row,now));
        if allowed.is_zero() { return Err(WorkRefusal::Stale); }
        let deadline=reservation.deadline().min(started.checked_add(allowed).ok_or(WorkRefusal::Stale)?);
        let turn=self.session.native_turn_abort_probe(self.handle).ok_or(WorkRefusal::Stale)?;
        let abort:Arc<dyn Fn()->bool+Send+Sync>=Arc::new(move ||
            Instant::now()>=deadline || Timestamp::now()>=expires || turn());
        if abort() || !self.command_evidence_selection_current(selection,product) {
            return Err(WorkRefusal::Stale);
        }
        let coverage=self.command_evidence_coverage().ok_or(WorkRefusal::Stale)?;
        if coverage.digest()!=selection.coverage || abort()
            || self.current().as_ref()!=Some(binding)
            || !self.approval().is_some_and(|grant|grant.permits_encoding(
                product.owner().as_bytes(),product.release().as_bytes(),product.partition().as_bytes(),
                binding.job_revision.get())) || abort() {
            return Err(WorkRefusal::Stale);
        }
        // Spend exactly once only after the actual resource and latest
        // source are admitted. A failed/late load cannot be retried.
        if !self.work.take_command_evidence_advice(product.owner().as_bytes(),product.release().as_bytes(),
            product.partition().as_bytes(),binding.job_revision.get()) {return Err(WorkRefusal::Denied);}
        let scope=binding.admission.scope();
        let pin=product.package_pin();
        let factory=product.factory();
        let model=NativeModel::default();
        model.start(pin,factory.interface,product.weights(),scope,|package| {
            if abort() { return Err(Error::Cancelled); }
            let engine=(factory.construct)(package)?;
            if abort() { return Err(Error::Cancelled); }
            Ok(engine)
        }).map_err(WorkRefusal::Model)?;
        // Full live read adjacent to inference, including process receipts.
        let result=if abort() || !self.command_evidence_selection_current(selection,product) {
            Err(WorkRefusal::Stale)
        } else {
            let stop=Arc::clone(&abort);
            model.infer_pinned_cancellable(scope,pin,coverage.input().clone(),move ||stop())
                .map_err(WorkRefusal::Model)
        };
        // Always stop/drop before allowing the actual permit to return.
        let stopped=model.stop().map_err(WorkRefusal::Model);
        drop(model);
        stopped?;
        let output=result?;
        if abort() || output.rows().len()!=coverage.input().rows().len()
            || !self.command_evidence_selection_current(selection,product) || abort() {
            return Err(WorkRefusal::Stale);
        }
        drop(reservation);
        // Caller consumes only under the same live selection. These
        // embeddings are not evidence or a decision.
        Ok(output)
    }

    fn approval(&self) -> Option<harw_ops::work_driver::HostedReview> {
        self.current_control()?;
        let grant:harw_ops::work_driver::HostedReview=
            serde_json::from_value(self.work.operator_review()?.clone()).ok()?;
        self.current_control()?;
        grant.valid().then_some(grant)
    }

    fn admitted_row(&self, work: &ApprovedWork, goal: &Goal, plan: &Plan)
        -> Option<(StoredJob, Option<ContentDigest>)>
    {
        if !work.owns_store(self.jobs) { return None; }
        if let Some(first) = work.claimed(self.issued) { return Some((first, None)); }
        let grant = self.approval()?;
        let row = self.jobs.get(&self.claim.token.work_id).ok()?;
        // This is the shared journal continuity check, not model
        // admission. Each concrete purpose has an independent product gate.
        if !grant.contains_revision(row.revision) { return None; }
        let entries = self.jobs.driver_observations(&row).ok()?;
        if work.continued(self.issued, &entries)? != row { return None; }
        let (_, digest) = harw_ops::work_driver::observations::claimed_history(
            self.jobs, &row, &self.claim.token, goal, plan,
        )?;
        if work.continued(self.issued, &entries)? != row { return None; }
        self.current_control()?;
        Some((row, Some(digest)))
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
    fn artifact(&self) -> Option<harw_agent_artifact::ArtifactDigest> {
        self.current_control()?;
        if let Some(digest) = self.embedded {
            return Some(digest);
        }
        let ambient = crate::embedded_uia::embedded_uia()?;
        let snapshot = harw_agent_dsl::executable::ExecutableAgentIr::from(&ambient.ir).snapshot_id();
        (self.session.executable_snapshot_id() == Some(&snapshot)).then(|| ambient.artifact.digest())
    }

    fn admits_session(&self, session: &AgentSession) -> bool {
        std::ptr::eq(self.session, session)
    }
    fn take_advice(&self, jobs: &JobStore) -> bool {
        std::ptr::eq(self.jobs, jobs) && self.work.take_advice()
    }
    fn take_admitted_product(&self,jobs:&JobStore,product:&LinkedWorkProduct,bound:&TurnBinding)->bool {
        std::ptr::eq(self.jobs,jobs) && self.current().as_ref()==Some(bound)
            && self.admits_product(product,bound) && self.artifact()==Some(product.owner)
            && self.work.take_work_advice(product.owner.as_bytes(),product.release.as_bytes(),bound.job_revision.get())
            && self.current().as_ref()==Some(bound) && self.artifact()==Some(product.owner)
    }


    fn admits_product(&self, product: &LinkedWorkProduct, bound: &TurnBinding) -> bool {
        // A history-only request cannot silently spend its single review
        // on revision one. Preserve the legacy path for plain enqueues.
        if bound.job_revision.get() == 1 {
            return self.current().as_ref() == Some(bound)
                && self.work.plain_enqueue_review()
                && self.current().as_ref() == Some(bound);
        }
        self.approval().is_some_and(|grant| grant.permits(
            product.owner.as_bytes(), product.release.as_bytes(), bound.job_revision.get(),
        )) && self.current().as_ref() == Some(bound)
    }

    fn current(&self) -> Option<TurnBinding> {
        self.current_control()?;
        let (work, owner_generation, revision, expires_at) =
            self.work.observation::<ApprovedWork>(self.session,self.handle)?;
        if !work.owns_store(self.jobs) {
            return None;
        }
        let (goal, plan) = work.latest()?;
        let (row, history) = self.admitted_row(work, &goal, &plan)?;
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
        if let Some(digest) = history {
            let grant=self.approval()?;
            match grant.purpose {
                harw_ops::work_driver::ReviewPurpose::ReviewCommandHistoryV1 =>
                    bytes.extend_from_slice(b"/review-command-history/v1"),
                harw_ops::work_driver::ReviewPurpose::EncodeCommandEvidenceV1 => {
                    bytes.extend_from_slice(b"/encode-command-evidence/v1");
                    bytes.extend_from_slice(grant.asset.as_bytes());
                    bytes.extend_from_slice(grant.release.as_bytes());
                    bytes.extend_from_slice(grant.partition?.as_bytes());
                }
                harw_ops::work_driver::ReviewPurpose::EncodeGoalHistoryV1 => {
                    bytes.extend_from_slice(b"/encode-goal-history/v1");
                    bytes.extend_from_slice(grant.asset.as_bytes());
                    bytes.extend_from_slice(grant.release.as_bytes());
                    bytes.extend_from_slice(grant.partition?.as_bytes());
                }
                harw_ops::work_driver::ReviewPurpose::EncodePlanHistoryV1 => {
                    bytes.extend_from_slice(b"/encode-plan-history/v1");
                    bytes.extend_from_slice(grant.asset.as_bytes());
                    bytes.extend_from_slice(grant.release.as_bytes());
                    bytes.extend_from_slice(grant.partition?.as_bytes());
                }
            }
            bytes.extend_from_slice(&row.revision.to_be_bytes());
            bytes.extend_from_slice(digest.as_bytes());
        }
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
        let (work, ..) = self.work.observation::<ApprovedWork>(self.session,self.handle)?;
        let pair = work.latest()?;
        self.admitted_row(work, &pair.0, &pair.1)?;
        self.current_control()?;
        Some(pair)
    }
}
