//! Accept only the occurrence previously reviewed on this coordinator.
//! No workspace, plan, approval decision or launcher option comes from the
//! device. A preview is read-only. Losing a reply never rearms a worker.

use std::{
    fs::File,
    num::NonZeroU32,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_authority::WorkspaceBinding;
use harw_plan_bridge::trigger_cycle::{
    PersonalTriggerCycles, TriggerCycleRequest, TriggerCycleReview,
};
use harw_protocol::{
    PortError,
    uia::{
        AssistantCycleOffer, AssistantCycleStartReply, AssistantCycleStartState,
        AssistantOwnerWorkReference,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantDeliveryGuard, HostConnection, HostError,
    PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_session_store::{
    ApprovalStore, JobStore, SessionStoreError, TranscriptStore, TriggerAdmissionStore,
};
use jiff::Timestamp;
use serde_json::Value;

use super::{
    OwnerAdmission, Target, as_host_error, device_approval_id, execution, launch, local_owner,
    open_private, require_device_approval, require_local_writer, resolve_workspace,
    revalidate_workspace, review_confirmation, selector, trigger_key, validate_source,
};

type CurrentRoute = Box<dyn Fn(&PersonalUiaRecord) -> bool + Send>;

pub(crate) struct Mount {
    pub(crate) home: PathBuf,
    pub(crate) remote_dir: PathBuf,
    pub(crate) instance_state: Arc<File>,
    pub(crate) current: CurrentRoute,
}

struct Reviewed {
    review: TriggerCycleReview,
    workspace: WorkspaceBinding,
    trust: String,
    directory: (u64, u64),
    execution: execution::Binding,
    offer: AssistantCycleOffer,
}

struct Local<'a> {
    mount: &'a Mount,
    target: &'a Target,
    admission: &'a AssistantAdmission,
    approvals: ApprovalStore,
    triggers: TriggerAdmissionStore,
    jobs: JobStore,
}

impl Mount {
    pub(crate) async fn preview(
        self,
        connection: Arc<HostConnection>,
        source: AssistantOwnerWorkReference,
    ) -> Result<(AssistantCycleOffer, AssistantDeliveryGuard), PortError> {
        let (offer, _, held) = self.visit(connection, source, None).await?;
        Ok((offer, held))
    }

    pub(crate) async fn start(
        self,
        connection: Arc<HostConnection>,
        offer: AssistantCycleOffer,
    ) -> Result<(AssistantCycleStartReply, AssistantDeliveryGuard), PortError> {
        offer.validate().map_err(|_| PortError::Revoked)?;
        let (offer, state, held) = self
            .visit(connection, offer.source.clone(), Some(offer))
            .await?;
        Ok((
            AssistantCycleStartReply {
                offer,
                state: state.ok_or(PortError::Revoked)?,
            },
            held,
        ))
    }

    async fn visit(
        self,
        connection: Arc<HostConnection>,
        source: AssistantOwnerWorkReference,
        expected: Option<AssistantCycleOffer>,
    ) -> Result<
        (
            AssistantCycleOffer,
            Option<AssistantCycleStartState>,
            AssistantDeliveryGuard,
        ),
        PortError,
    > {
        let (admission, held) = connection
            .admit_personal_cycle(&source)
            .await
            .map_err(|_| PortError::Revoked)?;
        // Opening an administrative target loads the private profile and
        // verifies the local coordinator via AuthHub. Do all disk I/O off
        // the transport executor, before taking the final authority locks.
        let (offer, state) = tokio::task::spawn_blocking(move || {
            let target = tokio::runtime::Handle::current()
                .block_on(Target::open(
                    &self.home,
                    &admission.member().device,
                    Some(source.instance.key.instance_id.as_str()),
                ))
                .map_err(|_| HostError::Revoked)?;
            let local = Local::open(&self, &target, &admission)?;
            let reviewed = target.with_current_catalog(|catalog, record| {
                local.reconstruct(catalog, record, source.clone())
            })?;
            if expected
                .as_ref()
                .is_some_and(|offer| offer != &reviewed.offer)
            {
                return Err(HostError::Revoked);
            }

            // Do not re-enter membership, grant, receipt or catalog gates
            // inside the host commit. It rechecks this same carrier, source,
            // roster, grant, epoch and catalog in the personal writer order.
            reviewed.execution.current_config(&self.home, &target)?;
            let state = connection.with_current_personal_cycle(&admission, &source, || {
                local.check_and_commit(&reviewed, expected.is_some())
            })?;
            if state == Some(AssistantCycleStartState::Admitted) {
                local.launch_once(&reviewed.offer);
            }
            Ok((reviewed.offer, state))
        })
        .await
        .map_err(|_| PortError::Revoked)?
        .map_err(|_| PortError::Revoked)?;
        Ok((offer, state, held))
    }
}

impl<'a> Local<'a> {
    fn open(
        mount: &'a Mount,
        target: &'a Target,
        admission: &'a AssistantAdmission,
    ) -> Result<Self, HostError> {
        if target.remote_dir() != mount.remote_dir || target.member() != admission.member() {
            return Err(HostError::Revoked);
        }
        let profile =
            harw_home::profile_dir(&mount.home, target.profile_name()).map_err(as_host_error)?;
        let instance = target.instance_dir();
        Ok(Self {
            mount,
            target,
            admission,
            approvals: ApprovalStore::new(&instance),
            triggers: TriggerAdmissionStore::new(&instance),
            jobs: JobStore::new(&profile),
        })
    }

    fn require_mount(&self) -> Result<(), HostError> {
        require_local_writer(self.target)?;
        let current = open_private(&self.target.instance_dir())?.metadata()?;
        let original = self.mount.instance_state.metadata()?;
        if (current.dev(), current.ino()) != (original.dev(), original.ino())
            || harw_home::active_profile_name(&self.mount.home) != self.target.profile_name()
            || !(self.mount.current)(self.target.record())
            || Timestamp::now() >= self.admission.expires_at()
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn reconstruct(
        &self,
        catalog: &PersonalUiaCatalog,
        record: &PersonalUiaRecord,
        source: AssistantOwnerWorkReference,
    ) -> Result<Reviewed, HostError> {
        self.require_mount()?;
        let grant = self.target.current_delegate_grant()?;
        if grant.revision != self.admission.grant_revision()
            || grant.expires_at != self.admission.expires_at()
        {
            return Err(HostError::Revoked);
        }
        let id = device_approval_id(&source, self.target.member(), grant.revision)?;
        let payload = self
            .approvals
            .payload(&record.canonical_session, &id)?
            .ok_or(HostError::NotFound)?;
        let request: TriggerCycleRequest =
            serde_json::from_value(payload.get("request").ok_or(HostError::Revoked)?.clone())
                .map_err(as_host_error)?;
        let epoch = source.instance.coordinator.epoch;
        if request.approval.session != record.canonical_session
            || request.approval.request != id
            || request.key != trigger_key(record, request.key.trigger.clone())?
            || request.fence.owner_epoch != epoch.get()
            || request.fence.grant_revision != grant.revision.get()
            || request.fence.trigger_revision != 1
            || request.source_revision != record.config_revision
        {
            return Err(HostError::Revoked);
        }
        validate_source(&source, record, epoch, &request.spec.objective)?;
        let path = payload
            .get("canonical_root")
            .and_then(Value::as_str)
            .ok_or(HostError::Revoked)?;
        let home = &self.mount.home;
        let workspace = resolve_workspace(home, &request.key.tenant, Path::new(path))?;
        let review = TriggerCycleReview::prepare(request, &workspace, &local_owner())
            .map_err(as_host_error)?;
        if review.approval_payload() != &payload {
            return Err(HostError::Revoked);
        }
        require_device_approval(&self.approvals, &review)?;
        let root = self.target.instance_dir().join("transcripts");
        let _private = open_private(&root)?;
        let receipt = read_persistent_uia_completed_receipt(
            catalog,
            record,
            &TranscriptStore::new(&root),
            self.target.member(),
            PersonalUiaReceiptRequest {
                client_request_id: &source.client_request_id,
                user_message: &source.user_message,
                assistant_message: &source.assistant_message,
                text_digest: source.text_digest,
            },
        )?;
        let trust =
            harw_home::trust::project_digest(workspace.canonical_root()).map_err(as_host_error)?;
        let metadata = workspace.canonical_root().metadata()?;
        let directory = (metadata.dev(), metadata.ino());
        // The records come from the retained preparation. The comparison with
        // the approved source below refuses any other set.
        let work = review
            .schedule()
            .occurrence_id()
            .ok_or(HostError::Revoked)?;
        let retained = execution::Prepared::read(&self.jobs, &work)?;
        let worker = if retained.memories().is_empty() {
            crate::personal_uia_chat_settings::worker_route(
                &open_private(&self.target.instance_dir())?,
                record,
            )?
        } else {
            // Released for the assistant's own model only.
            None
        };
        let execution = execution::Binding::prepare(
            home,
            self.target,
            record,
            epoch,
            receipt.witness_digest(),
            trust.clone(),
            directory,
            worker,
        )?
        .with_memories(retained.memories().to_vec())?
        .for_device(&id)?;
        if execution.source()? != review.schedule().source
            || execution.original_grant() != grant.revision
            || execution.original_grant_expiry() != grant.expires_at
        {
            return Err(HostError::Revoked);
        }
        let offer = make_offer(record, source, &review)?;
        Ok(Reviewed {
            review,
            workspace,
            trust,
            directory,
            execution,
            offer,
        })
    }

    fn check_and_commit(
        &self,
        reviewed: &Reviewed,
        confirmed: bool,
    ) -> Result<Option<AssistantCycleStartState>, HostError> {
        self.require_mount()?;
        let review = &reviewed.review;
        let work = &reviewed.offer.activity.work_id;
        revalidate_workspace(
            &self.mount.home,
            &reviewed.workspace,
            &reviewed.trust,
            reviewed.directory,
        )?;
        recheck_preparation(
            &self.approvals,
            &self.triggers,
            &self.jobs,
            review,
            work,
            &reviewed.execution,
        )?;
        // Follow routes are checked by the live publication above. Fixed
        // routes also have to match the approved destination at commit.
        if self.target.record().profile_policy.is_none() {
            reviewed
                .execution
                .current_config(&self.mount.home, self.target)?;
        }
        if !confirmed {
            return Ok(None);
        }
        let state = confirmed_state(
            &self.mount.home,
            self.target,
            &self.jobs,
            work,
            &reviewed.execution,
        )?;
        let principal = local_owner();
        let authority = OwnerAdmission {
            workspace: &reviewed.workspace,
            principal: &principal,
            now: Timestamp::now(),
            review,
        };
        if authority.now >= self.admission.expires_at() {
            return Err(HostError::Revoked);
        }
        let occurrence = PersonalTriggerCycles::new(&self.approvals, &self.triggers, &self.jobs)
            .submit(&authority, review)
            .map_err(as_host_error)?;
        if occurrence.work_id() != work || !occurrence.admitted() {
            return Err(HostError::Revoked);
        }
        Ok(Some(state))
    }

    fn launch_once(&self, offer: &AssistantCycleOffer) {
        // The test harness itself is not a worker executable.
        #[cfg(test)]
        if !launch::fixture_enabled(&self.mount.home) {
            return;
        }
        // Admission is durable even if launch fails or its reply is lost.
        // Only local, explicit recovery may replace a worker ticket.
        let activity = &offer.activity;
        match launch::start(
            &self.mount.home,
            self.target,
            &self.jobs,
            &activity.trigger_id,
            &activity.work_id,
            false,
        ) {
            Ok(launch::LaunchOutcome::Requested | launch::LaunchOutcome::AlreadyRecorded) => {}
            _ => tracing::warn!(
                "Personal UIA occurrence admitted, detached launch needs local review"
            ),
        }
    }
}

pub(super) fn recheck_preparation(
    approvals: &ApprovalStore,
    triggers: &TriggerAdmissionStore,
    jobs: &JobStore,
    review: &TriggerCycleReview,
    work: &harw_types::WorkId,
    binding: &execution::Binding,
) -> Result<(), HostError> {
    require_device_approval(approvals, review)?;
    review_confirmation(triggers, review, None)?;
    if !execution::Prepared::read(jobs, work)?.matches(review.schedule(), binding) {
        return Err(HostError::Revoked);
    }
    Ok(())
}

/// A repeated start reattaches to its admitted job. Only a new job is subject
/// to the owner's pause. The caller holds the catalog lock.
pub(super) fn start_state(
    target: &Target,
    jobs: &JobStore,
    work: &harw_types::WorkId,
) -> Result<AssistantCycleStartState, HostError> {
    match jobs.get(work) {
        Ok(_) => Ok(AssistantCycleStartState::AlreadyAdmitted),
        Err(SessionStoreError::JobNotFound { .. }) => {
            target.require_new_work()?;
            Ok(AssistantCycleStartState::Admitted)
        }
        Err(error) => Err(error.into()),
    }
}

/// State of a confirmed start. Only a new job needs its named records now. An
/// admitted one returns its state even after a withdrawal.
pub(super) fn confirmed_state(
    home: &Path,
    target: &Target,
    jobs: &JobStore,
    work: &harw_types::WorkId,
    binding: &execution::Binding,
) -> Result<AssistantCycleStartState, HostError> {
    let state = start_state(target, jobs, work)?;
    if state == AssistantCycleStartState::Admitted {
        binding.require_memories(home, target)?;
    }
    Ok(state)
}

fn make_offer(
    record: &PersonalUiaRecord,
    source: AssistantOwnerWorkReference,
    review: &TriggerCycleReview,
) -> Result<AssistantCycleOffer, HostError> {
    let count = |len| {
        u32::try_from(len)
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or(HostError::Revoked)
    };
    let request = review.request();
    let schedule = review.schedule();
    let activity = selector(
        record,
        source.instance.coordinator.epoch,
        schedule.key.trigger.clone(),
        schedule.occurrence_id().ok_or(HostError::Revoked)?,
    )?;
    let offer = AssistantCycleOffer {
        source,
        activity,
        approval_digest: schedule.approval,
        due_at: request.due_at,
        expires_at: request.expires_at,
        token_budget: request.token_budget,
        read_targets: count(request.spec.read_targets.len())?,
        checks: count(request.spec.acceptance.len())?,
    };
    offer.validate().map_err(|_| HostError::Revoked)?;
    Ok(offer)
}
