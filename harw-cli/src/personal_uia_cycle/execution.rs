//! Immutable retained execution authority for Personal UIA trigger jobs.

use std::{
    cell::Cell,
    collections::BTreeMap,
    num::NonZeroU64,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use harw_core::{ModelError, ModelFuture, ModelProvider, ModelRequest};
use harw_job_runtime::{JobClaim, LeaseToken, StoredJob};
use harw_job_store::{RecordStore, StoreError};
use harw_memory::routing::federation::WorkRecordRef;
use harw_plan_bridge::{
    CYCLE_RECORD_SCHEMA, CycleStore, LeaseHold, LeaseLivenessGuard, OBSERVATION_SCHEMA,
    RunObservationV1,
};
use harw_protocol::uia::AssistantCycleResult;
use harw_provider_http::ExactRequestAdmission;
use harw_session_host::{
    HostError,
    record::RecordStore as HostRecords,
    uia_catalog::{PersonalUiaModelRoute, PersonalUiaRecord},
};
use harw_session_store::job_store::JobLeaseGuard;
use harw_session_store::{JobStore, TriggerAdmissionStore, TriggerSchedule};
use harw_types::{ContentDigest, DeviceId, ItemId, ModelId, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{Target, as_host_error, digest, resolve_workspace, revalidate_workspace};
use crate::personal_uia_memory::{
    MAX_WORK_RECORD_BYTES, WorkAuthority, with_background_records, work_records_stand,
};

const SIDECARS: &str = "personal-intent-cycles";
const MAX_BINDING_BYTES: usize = 8192;
/// Never names the record or the reason.
const SOURCE_WITHDRAWN: &str =
    "Eine für diese Arbeit freigegebene Erinnerung ist nicht mehr verfügbar.";

/// A lasting refusal of a named record. A busy or unreadable store proves no
/// withdrawal and keeps its own error.
fn withdrawal(error: HostError) -> HostError {
    match error {
        HostError::Denied(_) | HostError::Revoked | HostError::NotFound => {
            HostError::Denied(SOURCE_WITHDRAWN.into())
        }
        other => other,
    }
}

/// Whether the work ended because one of its named records lost its right.
pub(crate) fn source_withdrawn(error: &HostError) -> bool {
    matches!(error, HostError::Denied(reason) if reason == SOURCE_WITHDRAWN)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    receipt: ContentDigest,
    catalog_record: ContentDigest,
    home_directory: (u64, u64),
    profile: String,
    profile_directory: (u64, u64),
    instance: harw_protocol::uia::AssistantInstanceRef,
    config_revision: NonZeroU64,
    device: DeviceId,
    member_node: harw_types::NodeId,
    member_pin: [u8; 32],
    member_revision: u64,
    grant_revision: NonZeroU64,
    grant_expiry: Timestamp,
    workspace_digest: String,
    workspace_directory: (u64, u64),
    route: PersonalUiaModelRoute,
    destination: ContentDigest,
    // Preserve the exact source digest of existing local Owner submissions.
    // The device path must retain its stronger grant after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_approval: Option<ItemId>,
    // The records that this work may show its model, never their text. An
    // older worker refuses a binding with this field instead of ignoring it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    memories: Vec<WorkRecordRef>,
}

impl Binding {
    /// `worker` is another approved model of the menu for this work. None
    /// keeps the route of the assistant.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare(
        home: &Path,
        target: &Target,
        record: &PersonalUiaRecord,
        epoch: NonZeroU64,
        receipt: ContentDigest,
        workspace_digest: String,
        workspace_directory: (u64, u64),
        worker: Option<PersonalUiaModelRoute>,
    ) -> Result<Self, HostError> {
        let route = match worker {
            Some(route) => route,
            None => record.model_route.clone().ok_or(HostError::Revoked)?,
        };
        let (_, destination) = worker_config(home, target, &route)?;
        let member = target.member();
        let grant = target.current_send_grant()?;
        Ok(Self {
            receipt,
            catalog_record: digest(record)?,
            home_directory: directory_identity(home)?,
            profile: target.profile_name().to_owned(),
            profile_directory: directory_identity(
                &harw_home::profile_dir(home, target.profile_name()).map_err(as_host_error)?,
            )?,
            instance: super::instance(record, epoch),
            config_revision: record.config_revision,
            device: member.device.clone(),
            member_node: member.node.clone(),
            member_pin: member.key_fingerprint,
            member_revision: member.issued_revision,
            grant_revision: grant.revision,
            grant_expiry: grant.expires_at,
            workspace_digest,
            workspace_directory,
            route,
            destination,
            device_approval: None,
            memories: Vec::new(),
        })
    }

    /// Name the reviewed records before the source commitment is built. The
    /// caller has prepared the assistant's own route, because no other model
    /// may read them. [`Self::require_memories`] refuses any other route.
    pub(super) fn with_memories(mut self, records: Vec<WorkRecordRef>) -> Result<Self, HostError> {
        if records.is_empty() {
            return Ok(self);
        }
        if !self.memories.is_empty() || !WorkRecordRef::valid_set(&records) {
            return Err(HostError::Revoked);
        }
        self.memories = records;
        Ok(self)
    }

    pub(super) fn memories(&self) -> &[WorkRecordRef] {
        &self.memories
    }

    /// Every named record still has its exact revision and right. The caller
    /// holds epoch, catalog and the device grant of this binding.
    pub(super) fn require_memories(&self, home: &Path, target: &Target) -> Result<(), HostError> {
        if self.memories.is_empty() {
            return Ok(());
        }
        self.with_memory_authority(home, target, |authority| {
            work_records_stand(authority, &self.memories).map(drop)
        })
    }

    fn with_memory_authority<T>(
        &self,
        home: &Path,
        target: &Target,
        operation: impl FnOnce(&WorkAuthority<'_>) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let catalog = target.record();
        if catalog.model_route.as_ref() != Some(&self.route) {
            return Err(withdrawal(HostError::Revoked));
        }
        let directory = super::open_private(&target.instance_dir())?;
        operation(&WorkAuthority {
            home,
            target,
            directory: &directory,
            catalog,
            send: (self.grant_revision, self.grant_expiry),
        })
        .map_err(withdrawal)
    }

    /// Include the exact approval in the source commitment before building
    /// either the device review or its independently reconstructed binding.
    pub(super) fn for_device(mut self, approval_id: &ItemId) -> Result<Self, HostError> {
        let suffix = approval_id
            .as_str()
            .strip_prefix(super::DEVICE_APPROVAL_PREFIX)
            .ok_or(HostError::Revoked)?;
        if self.device_approval.is_some()
            || !suffix
                .parse::<ContentDigest>()
                .is_ok_and(|id| id.to_string() == suffix)
        {
            return Err(HostError::Revoked);
        }
        self.device_approval = Some(approval_id.clone());
        Ok(self)
    }

    /// Reopen the exact reviewed route. Following a profile never changes
    /// the provider, model or destination of an already approved job.
    pub(super) fn current_config(
        &self,
        home: &Path,
        target: &Target,
    ) -> Result<harw_config::ResolvedConfig, HostError> {
        let (config, destination) = worker_config(home, target, &self.route)?;
        if destination != self.destination {
            return Err(HostError::Revoked);
        }
        Ok(config)
    }

    pub(super) fn source(&self) -> Result<ContentDigest, HostError> {
        digest(&("harw.personal-uia.cycle-execution/v1", self))
    }

    pub(super) fn review_route(&self) -> &PersonalUiaModelRoute {
        &self.route
    }

    pub(super) fn review_destination(&self) -> ContentDigest {
        self.destination
    }

    pub(super) fn original_grant(&self) -> NonZeroU64 {
        self.grant_revision
    }

    pub(super) fn original_grant_expiry(&self) -> Timestamp {
        self.grant_expiry
    }

    pub(super) fn persist(
        self,
        jobs: &JobStore,
        schedule: &TriggerSchedule,
        work_id: &WorkId,
    ) -> Result<(), HostError> {
        let binding = Prepared {
            schedule: schedule.clone(),
            binding: self,
        };
        binding.validate(work_id)?;
        let store = RecordStore::<()>::create_ambient(jobs.root()).map_err(as_host_error)?;
        let _lock = store.lock(work_id.as_str()).map_err(as_host_error)?;
        let wire = serde_json::to_vec(&binding).map_err(as_host_error)?;
        if wire.len() > MAX_BINDING_BYTES {
            return Err(HostError::Revoked);
        }
        if let Some(original) = store
            .read_sidecar(SIDECARS, work_id.as_str())
            .map_err(as_host_error)?
        {
            return if wire == original {
                Ok(())
            } else {
                Err(HostError::Revoked)
            };
        }
        store
            .write_sidecar_checked(SIDECARS, work_id.as_str(), &wire, || {
                Ok::<(), StoreError>(())
            })
            .map_err(as_host_error)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Prepared {
    schedule: TriggerSchedule,
    binding: Binding,
}

impl Prepared {
    /// The route which was frozen with the approval.
    pub(super) fn route(&self) -> &PersonalUiaModelRoute {
        &self.binding.route
    }

    /// The records which were frozen with the approval.
    pub(super) fn memories(&self) -> &[WorkRecordRef] {
        &self.binding.memories
    }

    pub(super) fn matches(&self, schedule: &TriggerSchedule, binding: &Binding) -> bool {
        &self.schedule == schedule && &self.binding == binding
    }

    fn validate(&self, work_id: &WorkId) -> Result<(), HostError> {
        let instance = &self.binding.instance;
        if self.schedule.occurrence_id().as_ref() != Some(work_id)
            || self.schedule.source != self.binding.source()?
            || self.schedule.key.tenant != instance.key.scope.tenant
            || self.schedule.key.instance.as_str() != instance.key.instance_id.as_str()
            || self.schedule.source_revision != self.binding.config_revision.get()
            || self.schedule.fence.owner_epoch != instance.coordinator.epoch.get()
            || self.schedule.fence.grant_revision != self.binding.grant_revision.get()
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    pub(super) fn read(jobs: &JobStore, work_id: &WorkId) -> Result<Self, HostError> {
        let store = RecordStore::<()>::open_existing_ambient(jobs.root())
            .map_err(as_host_error)?
            .ok_or(HostError::Revoked)?;
        let wire = store
            .read_sidecar(SIDECARS, work_id.as_str())
            .map_err(as_host_error)?
            .filter(|wire| wire.len() <= MAX_BINDING_BYTES)
            .ok_or(HostError::Revoked)?;
        let prepared: Self = serde_json::from_slice(&wire).map_err(as_host_error)?;
        prepared.validate(work_id)?;
        Ok(prepared)
    }

    pub(super) fn source(&self) -> ContentDigest {
        self.schedule.source
    }

    pub(super) fn is_for_trigger(&self, trigger: &WorkId) -> bool {
        self.trigger() == trigger
    }

    pub(super) fn trigger(&self) -> &WorkId {
        &self.schedule.key.trigger
    }

    pub(super) async fn target(&self, home: &Path) -> Result<Target, HostError> {
        Target::open(
            home,
            &self.binding.device,
            Some(self.binding.instance.key.instance_id.as_str()),
        )
        .await
        .map_err(as_host_error)
    }

    pub(super) fn with_current<T>(
        &self,
        home: &Path,
        cwd: &Path,
        jobs: &JobStore,
        target: &Target,
        job: &harw_job_runtime::StoredJob,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let binding = &self.binding;
        let profile = harw_home::profile_dir(home, target.profile_name()).map_err(as_host_error)?;
        if profile.join("jobs") != jobs.root()
            || job.scope.tenant() != &self.schedule.key.tenant
            || target.profile_name() != binding.profile
            || directory_identity(home)? != binding.home_directory
            || directory_identity(&profile)? != binding.profile_directory
        {
            return Err(HostError::Revoked);
        }
        let records = HostRecords::new(&target.remote_dir().join("host"));
        let mut effect = Some(effect);
        retry_epoch_window(
            job.lease.is_some() || !binding.memories.is_empty(),
            || {
                let contended = Cell::new(false);
                let result = records
                    .try_with_current_durable_epoch(|epoch| {
                        self.with_authority(target, epoch, || {
                            self.require_matching_operation(home, cwd, jobs, target, job)?;
                            let checked = binding.require_memories(home, target);
                            checked_effect(&contended, checked, &mut effect)
                        })
                    })?
                    .transpose();
                if contended.get() { Ok(None) } else { result }
            },
            std::thread::sleep,
        )
    }

    /// The caller holds the epoch lock. No grant or catalog lock can escape
    /// into a later epoch retry.
    fn with_authority<T>(
        &self,
        target: &Target,
        epoch: NonZeroU64,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let binding = &self.binding;
        target.with_current_catalog(|catalog, record| {
            if !same_coordinator(binding, record, epoch)? {
                return Err(HostError::Revoked);
            }
            let checked = || catalog.with_exact_records(&[record], effect);
            if binding.device_approval.is_some() {
                target.with_current_delegate_grant(
                    epoch,
                    binding.grant_revision,
                    binding.grant_expiry,
                    checked,
                )
            } else {
                target.with_current_work_grant(
                    epoch,
                    binding.grant_revision,
                    binding.grant_expiry,
                    checked,
                )
            }
        })
    }

    fn require_matching_operation(
        &self,
        home: &Path,
        cwd: &Path,
        jobs: &JobStore,
        target: &Target,
        job: &harw_job_runtime::StoredJob,
    ) -> Result<(), HostError> {
        super::require_local_writer(target)?;
        let binding = &self.binding;
        let member = target.member();
        if member.device != binding.device
            || member.node != binding.member_node
            || member.key_fingerprint != binding.member_pin
            || member.issued_revision != binding.member_revision
        {
            return Err(HostError::Revoked);
        }
        let scope = resolve_workspace(home, &self.schedule.key.tenant, cwd)?;
        revalidate_workspace(
            home,
            &scope,
            &binding.workspace_digest,
            binding.workspace_directory,
        )?;
        let input = harw_plan_bridge::cycle_job::IntentCycleJobInput::from_job(job)?;
        if input.personal_execution != Some(self.schedule.source)
            || input.workspace_root.as_deref() != Some(scope.canonical_root())
            || input.learning_root.is_some()
            || TriggerAdmissionStore::new(&target.instance_dir())
                .read_existing_job(&self.schedule, &job.scope, &job.job.kind, &job.job.id, jobs)
                .map_err(as_host_error)?
                .is_none()
        {
            return Err(HostError::Revoked);
        }
        // Shared by launch, per-request HTTP admission, response release,
        // driver transactions and success publication. No job lock is held.
        binding.current_config(home, target)?;
        if Timestamp::now() >= binding.grant_expiry {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

/// A busy memory store leaves the effect untouched for another attempt. Once
/// the effect has started, its own errors keep their meaning.
fn checked_effect<T, E: FnOnce() -> Result<T, HostError>>(
    contended: &Cell<bool>,
    checked: Result<(), HostError>,
    effect: &mut Option<E>,
) -> Result<T, HostError> {
    if let Err(error) = checked {
        contended.set(matches!(error, HostError::Busy(_)));
        return Err(error);
    }
    effect.take().ok_or(HostError::Revoked)?()
}

// Wait only when the independently checked epoch lock or the memory store
// is contended, and only for a leased worker or work with named records.
// No authority lock survives a wait.
fn retry_epoch_window<T>(
    leased: bool,
    mut attempt: impl FnMut() -> Result<Option<T>, HostError>,
    mut wait: impl FnMut(Duration),
) -> Result<T, HostError> {
    if let Some(result) = attempt()? {
        return Ok(result);
    }
    if leased {
        for delay_ms in [10, 20, 40, 80] {
            wait(Duration::from_millis(delay_ms));
            if let Some(result) = attempt()? {
                return Ok(result);
            }
        }
    }
    Err(HostError::Busy(
        "Personal UIA coordinator epoch is changing".into(),
    ))
}

pub(crate) struct Execution {
    prepared: Prepared,
    target: Target,
    home: PathBuf,
    cwd: PathBuf,
    jobs: Arc<JobStore>,
    claim: JobClaim,
    model: Arc<dyn ModelProvider>,
    /// Set by the first check that found a named record withdrawn.
    withdrawn: AtomicBool,
}

fn note_withdrawal<T>(withdrawn: &AtomicBool, result: &Result<T, HostError>) {
    if result.as_ref().is_err_and(source_withdrawn) {
        withdrawn.store(true, Ordering::Release);
    }
}

fn current_claim(jobs: &JobStore, claim: &JobClaim) -> Result<StoredJob, HostError> {
    let job = jobs.get(&claim.job.id)?;
    if job.scope != claim.scope
        || job.job.attempts != 0
        || job.lease_epoch != 1
        || claim.lease.holder != crate::job_worker::PERSONAL_CYCLE_WORKER_ID
        || !claim.lease.matches_token(&claim.token)
        || !job.lease.as_ref().is_some_and(|lease| {
            lease.holder == claim.lease.holder && lease.matches_token(&claim.token)
        })
    {
        return Err(HostError::Revoked);
    }
    Ok(job)
}

impl Execution {
    pub(crate) async fn open(
        home: &Path,
        cwd: &Path,
        jobs: Arc<JobStore>,
        claim: &JobClaim,
    ) -> Result<Self, HostError> {
        let prepared = Prepared::read(&jobs, &claim.job.id)?;
        let binding = &prepared.binding;
        let target = prepared.target(home).await?;
        let job = current_claim(&jobs, claim)?;
        prepared.with_current(home, cwd, &jobs, &target, &job, || {
            WorkLease::acquire(&jobs, &claim.token, binding.grant_expiry).map(drop)
        })?;
        let config = binding.current_config(home, &target)?;
        let secrets = crate::secret_store::open_personal_uia_secret_resolver(
            home,
            &config,
            &binding.route.provider,
        )
        .map_err(as_host_error)?;
        let resolver = secrets
            .as_ref()
            .map(|value| value as &dyn harw_runtime::SecretResolver);
        let model = harw_runtime::model::build_persistent_uia_model(
            home,
            &config,
            &binding.route.provider,
            &binding.route.model,
            resolver,
        )
        .map_err(as_host_error)?;
        let execution = Self {
            prepared,
            target,
            home: home.to_owned(),
            cwd: cwd.to_owned(),
            jobs,
            claim: claim.clone(),
            model,
            withdrawn: AtomicBool::new(false),
        };
        execution.verify()?;
        Ok(execution)
    }

    pub(crate) fn model(&self) -> Arc<dyn ModelProvider> {
        Arc::clone(&self.model)
    }

    /// Only release a metered provider response to the proposer while the
    /// original execution binding is current. No policy lock spans the call.
    pub(crate) fn guard_responses(
        self: &Arc<Self>,
        model: Arc<dyn ModelProvider>,
    ) -> Arc<dyn ModelProvider> {
        let execution = Arc::clone(self);
        Arc::new(ResponseAdmission {
            model,
            current: Arc::new(move || execution.verify().is_ok()),
        })
    }

    pub(crate) fn model_id(&self) -> ModelId {
        self.prepared.binding.route.model.clone()
    }

    pub(crate) async fn during<F: std::future::Future>(
        self: &Arc<Self>,
        operation: F,
    ) -> F::Output {
        let execution = Arc::clone(self);
        ExactRequestAdmission::with_scope(move || execution.verify().is_ok(), operation).await
    }

    pub(crate) async fn verify_after_run(self: &Arc<Self>) -> Result<(), HostError> {
        let execution = Arc::clone(self);
        tokio::task::spawn_blocking(move || execution.verify())
            .await
            .map_err(as_host_error)?
    }

    fn with_current<T>(
        &self,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let job = current_claim(&self.jobs, &self.claim)?;
        let result = self.prepared.with_current(
            &self.home,
            &self.cwd,
            &self.jobs,
            &self.target,
            &job,
            effect,
        );
        note_withdrawal(&self.withdrawn, &result);
        result
    }

    /// Whether any check of this run found a named record withdrawn.
    pub(crate) fn source_withdrawn(&self) -> bool {
        self.withdrawn.load(Ordering::Acquire)
    }

    pub(crate) fn has_work_records(&self) -> bool {
        !self.prepared.memories().is_empty()
    }

    /// The labelled text of the named records for one request. None if this
    /// work names none. It is read again each time and never stored.
    pub(crate) fn work_records(&self) -> Result<Option<Zeroizing<String>>, HostError> {
        let binding = &self.prepared.binding;
        if binding.memories.is_empty() {
            return Ok(None);
        }
        let read = || {
            binding.with_memory_authority(&self.home, &self.target, |authority| {
                with_background_records(
                    authority,
                    &binding.memories,
                    MAX_WORK_RECORD_BYTES,
                    |text, _| Ok(Zeroizing::new(text.to_owned())),
                )
            })
        };
        // Reading has no effect, so a store that became busy is tried again.
        retry_epoch_window(
            true,
            || match self.with_current(read) {
                Err(HostError::Busy(_)) => Ok(None),
                other => other.map(Some),
            },
            std::thread::sleep,
        )
        .map(Some)
    }

    pub(crate) fn with_current_lease<T>(&self, effect: impl FnOnce() -> T) -> Result<T, HostError> {
        self.with_current(|| {
            let _lease = WorkLease::acquire(
                &self.jobs,
                &self.claim.token,
                self.prepared.binding.grant_expiry,
            )?;
            Ok(effect())
        })
    }

    pub(super) fn verify(&self) -> Result<(), HostError> {
        self.with_current_lease(|| ())
    }
}

/// A detached runner can publish only the execution verified by its own
/// worker. The cell is empty until that worker finishes its last check.
#[derive(Default)]
pub(crate) struct SuccessGuard(std::sync::OnceLock<Arc<Execution>>);

impl SuccessGuard {
    pub(crate) fn bind(&self, execution: &Arc<Execution>) -> bool {
        self.0.set(Arc::clone(execution)).is_ok()
    }
}

impl harw_core::durable_job_runner::JobSuccessAuthority for SuccessGuard {
    fn with_current(&self, token: &LeaseToken, publish: Box<dyn FnOnce(Timestamp) + '_>) {
        let Some(execution) = self.0.get().filter(|value| &value.claim.token == token) else {
            return;
        };
        // The runner takes the job lock inside publish. Taking a lease
        // guard here would deadlock. A denied check never invokes publish.
        let _ = execution.with_current(|| {
            publish(execution.prepared.binding.grant_expiry);
            Ok(())
        });
    }
}

// Hold the same epoch, membership, grant and catalog locks as request
// admission around each driver transaction. The store acquires the job
// lease inside that scope, then the cycle record lock. Never reacquire
// the authority locks from inside a held lease.
impl LeaseLivenessGuard for Execution {
    fn with_driver_authority(&self, operation: Box<dyn FnOnce() + '_>) -> Result<(), String> {
        self.with_current(|| {
            operation();
            Ok(())
        })
        .map_err(|_| "Personal UIA work authority unavailable".to_owned())
    }

    fn hold(&self, token: &LeaseToken) -> Result<Box<dyn LeaseHold>, String> {
        if token != &self.claim.token {
            return Err("Personal UIA claim changed".into());
        }
        let held = WorkLease::acquire(&self.jobs, token, self.prepared.binding.grant_expiry)
            .map_err(|_| "Personal UIA lease unavailable".to_owned())?;
        Ok(Box::new(held))
    }
}

struct WorkLease {
    lease: JobLeaseGuard,
    grant_expiry: Timestamp,
}

impl WorkLease {
    fn acquire(
        jobs: &JobStore,
        token: &LeaseToken,
        grant_expiry: Timestamp,
    ) -> Result<Self, HostError> {
        // Lease renewal can wait on a competing heartbeat. Do not start a
        // new operation if the grant expired while acquiring the job lock.
        let lease = jobs.hold_live_lease(token)?;
        lease.still_live()?;
        if Timestamp::now() >= grant_expiry {
            return Err(HostError::Revoked);
        }
        Ok(Self {
            lease,
            grant_expiry,
        })
    }
}

impl LeaseHold for WorkLease {
    fn still_live(&self) -> Result<(), String> {
        self.lease.still_live().map_err(|error| error.to_string())?;
        if Timestamp::now() >= self.grant_expiry {
            return Err("Personal UIA work grant expired".into());
        }
        Ok(())
    }
}

struct ResponseAdmission {
    model: Arc<dyn ModelProvider>,
    current: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl ModelProvider for ResponseAdmission {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            let response = self.model.respond(request).await;
            if response.is_ok() || matches!(&response, Err(ModelError::EmptyResponse)) {
                let current = Arc::clone(&self.current);
                if !tokio::task::spawn_blocking(move || current())
                    .await
                    .unwrap_or(false)
                {
                    return Err(ModelError::RequestFailed(
                        "the exact Personal UIA work authority is unavailable".to_owned(),
                    ));
                }
            }
            response
        })
    }

    fn pinned_model_id(&self) -> Option<String> {
        self.model.pinned_model_id()
    }

    fn pinned_provider_id(&self) -> Option<String> {
        self.model.pinned_provider_id()
    }

    fn pacing_wait(&self) -> Option<std::time::Duration> {
        self.model.pacing_wait()
    }
}

/// Resolve the original one-shot trigger from its immutable launch binding.
/// The caller holds the current owner, catalog, epoch and activity grant.
/// Observation cannot use or renew the original execution grant.
pub(crate) fn workbench_status(
    home: &Path,
    cwd: &Path,
    target: &Target,
    epoch: NonZeroU64,
    work: &WorkId,
) -> Result<super::TriggerJobStatus, HostError> {
    let profile = harw_home::profile_dir(home, target.profile_name()).map_err(as_host_error)?;
    let jobs = JobStore::new(&profile);
    let prepared = Prepared::read(&jobs, work)?;
    let binding = &prepared.binding;
    let member = target.member();
    if !same_coordinator(binding, target.record(), epoch)?
        || binding.config_revision != target.record().config_revision
        || binding.profile != target.profile_name()
        || binding.home_directory != directory_identity(home)?
        || binding.profile_directory != directory_identity(&profile)?
        || binding.device != member.device
        || binding.member_node != member.node
        || binding.member_pin != member.key_fingerprint
        || binding.member_revision != member.issued_revision
    {
        return Err(HostError::Revoked);
    }
    let schedule = &prepared.schedule;
    let workspace = resolve_workspace(home, &schedule.key.tenant, cwd)?;
    revalidate_workspace(
        home,
        &workspace,
        &binding.workspace_digest,
        binding.workspace_directory,
    )?;
    let input = super::IntentCycleJobInput::from_job(&jobs.get(work)?)?;
    if input.personal_execution != Some(schedule.source)
        || input.workspace_root.as_deref() != Some(workspace.canonical_root())
        || input.learning_root.is_some()
    {
        return Err(HostError::Revoked);
    }
    let directory = target.instance_dir();
    let approvals = super::ApprovalStore::new(&directory);
    let triggers = TriggerAdmissionStore::new(&directory);
    let cycles = super::PersonalTriggerCycles::new(&approvals, &triggers, &jobs);
    let authority = super::OwnerObservation {
        schedule,
        workspace: &workspace,
        principal: &super::local_owner(),
    };
    cycles
        .status(&authority, &schedule.key, work)
        .map_err(as_host_error)?
        .ok_or(HostError::NotFound)
}

/// The trigger of one retained cycle. None means that no launch binding is
/// kept. A damaged one is an error and never reads as absent.
pub(crate) fn cycle_trigger(jobs: &JobStore, work: &WorkId) -> Result<Option<WorkId>, HostError> {
    let Some(store) =
        RecordStore::<()>::open_existing_ambient(jobs.root()).map_err(as_host_error)?
    else {
        return Ok(None);
    };
    if store
        .read_sidecar(SIDECARS, work.as_str())
        .map_err(as_host_error)?
        .is_none()
    {
        return Ok(None);
    }
    Ok(Some(Prepared::read(jobs, work)?.trigger().clone()))
}

/// The records named by one retained cycle, also after their rights ended.
/// Empty without a launch binding. A damaged one is an error.
pub(super) fn retained_memories(
    jobs: &JobStore,
    work: &WorkId,
) -> Result<Vec<WorkRecordRef>, HostError> {
    if cycle_trigger(jobs, work)?.is_none() {
        return Ok(Vec::new());
    }
    Ok(Prepared::read(jobs, work)?.memories().to_vec())
}

/// Typed observations of exactly this verified attempt. They hold no text of a
/// model, an executor or the owner. Nothing is acknowledged or removed. Work
/// with named records yields none, so nothing drawn from them is learned.
pub(crate) fn finished_observations(
    jobs: &JobStore,
    work: &WorkId,
    result: AssistantCycleResult,
) -> Result<Vec<RunObservationV1>, HostError> {
    if !retained_memories(jobs, work)?.is_empty() {
        return Ok(Vec::new());
    }
    let cycle = CycleStore::open_existing_in_job_root(jobs.root())
        .map_err(as_host_error)?
        .ok_or(HostError::Revoked)?
        .load(work.as_str())
        .map_err(as_host_error)?;
    let epoch = result.attempt_epoch.get();
    let fence = cycle.checkpoint.fence;
    if cycle.schema_version != CYCLE_RECORD_SCHEMA
        || cycle.work_id != *work
        || cycle.in_flight.is_some()
        || fence.epoch != epoch
        || fence.sequence != result.sequence.get()
    {
        return Err(HostError::Revoked);
    }
    Ok(cycle
        .outbox
        .pending()
        .iter()
        .map(|entry| &entry.payload)
        .filter(|observation| {
            observation.schema_version == OBSERVATION_SCHEMA
                && observation.event_id.cycle_id == cycle.cycle_id
                && observation.epoch == epoch
        })
        .cloned()
        .collect())
}

fn directory_identity(path: &Path) -> Result<(u64, u64), HostError> {
    let directory = std::fs::File::from(harw_fsutil::open_dir_nofollow(path)?);
    harw_fsutil::ensure_owned_directory(&directory)?;
    let metadata = directory.metadata()?;
    if metadata.mode() & 0o022 != 0 {
        return Err(HostError::Revoked);
    }
    Ok((metadata.dev(), metadata.ino()))
}

fn same_coordinator(
    binding: &Binding,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
) -> Result<bool, HostError> {
    Ok(epoch >= binding.instance.coordinator.epoch
        && record.instance == binding.instance.key
        && record.coordinator_node == binding.instance.coordinator.node
        && record.coordinator_key == binding.instance.coordinator.key_fingerprint
        && digest(record)? == binding.catalog_record)
}

/// The assistant's own route, or another model from the approved menu at its
/// confirmed destination.
fn worker_config(
    home: &Path,
    target: &Target,
    route: &PersonalUiaModelRoute,
) -> Result<(harw_config::ResolvedConfig, ContentDigest), HostError> {
    let record = target.record();
    if record.model_route.as_ref() == Some(route) {
        return approved_config(home, target, route);
    }
    let policy = record.profile_policy.as_ref().ok_or(HostError::Revoked)?;
    let profile_name = target.profile_name();
    if harw_home::active_profile_name(home) != profile_name
        || !crate::personal_uia_model::authorizes_follow(target.remote_dir(), record)
    {
        return Err(HostError::Revoked);
    }
    let profile = harw_home::profile_dir(home, profile_name).map_err(as_host_error)?;
    let config = harw_config::discover_config(&[home.to_path_buf(), profile])
        .map_err(|_| HostError::Revoked)?;
    let selected = crate::personal_uia_model::approved_choice(&config, policy, route)
        .map_err(|_| HostError::Revoked)?;
    Ok((config, selected.destination))
}

/// Also used when reviewing the return of a job receipt to a followed
/// conversation. Call under the current Target membership and catalog guards.
pub(crate) fn approved_config(
    home: &Path,
    target: &Target,
    route: &PersonalUiaModelRoute,
) -> Result<(harw_config::ResolvedConfig, ContentDigest), HostError> {
    let record = target.record();
    if record.model_route.as_ref() != Some(route) {
        return Err(HostError::Revoked);
    }
    let profile_name = target.profile_name();
    let profile = harw_home::profile_dir(home, profile_name).map_err(as_host_error)?;
    if let Some(policy) = &record.profile_policy {
        // The policy signer may differ from the sender of this job. The
        // membership check is read-only under the existing roster guard.
        if harw_home::active_profile_name(home) != profile_name
            || !crate::personal_uia_model::authorizes_follow(target.remote_dir(), record)
        {
            return Err(HostError::Revoked);
        }
        // Use the gateway's exact layers. A project overlay must never select
        // the followed model, even if the profile directory is in a project.
        let config = harw_config::discover_config(&[home.to_path_buf(), profile])
            .map_err(|_| HostError::Revoked)?;
        let current = crate::personal_uia_model::followed_selection(&config, policy)
            .map_err(|_| HostError::Revoked)?;
        if &current.route != route {
            return Err(HostError::Revoked);
        }
        return Ok((config, current.destination));
    }
    let layers = harw_home::paths::config_layers_report_at_profile(home, profile_name, &profile)
        .map_err(as_host_error)?;
    let config = harw_config::discover_config(&layers.layers).map_err(as_host_error)?;
    let destination = destination(&config, route)?;
    Ok((config, destination))
}

pub(crate) fn destination(
    config: &harw_config::ResolvedConfig,
    route: &PersonalUiaModelRoute,
) -> Result<ContentDigest, HostError> {
    let selected = config
        .providers
        .get(route.provider.as_str())
        .filter(|provider| provider.enabled)
        .ok_or(HostError::Revoked)?;
    let target = harw_config::ModelRef::new(route.provider.as_str(), route.model.as_str());
    if !config
        .find_model(&target)
        .is_some_and(|model| {
            model.id == route.model.as_str() && model.provider == route.provider.as_str()
        })
    {
        return Err(HostError::Revoked);
    }
    harw_runtime::live_model::check_explicit_selection(
        config,
        Some(route.provider.as_str()),
        route.model.as_str(),
    )
    .map_err(as_host_error)?;
    let endpoint = ExactRequestAdmission::effective_endpoint(selected).map_err(as_host_error)?;
    let headers: BTreeMap<_, _> = selected.headers.iter().collect();
    // Record a commitment, not endpoint configuration or resolved credentials.
    digest(&(
        "harw.personal-uia.cycle-destination/v1",
        route,
        endpoint,
        &selected.api,
        &selected.auth,
        &selected.auth_header,
        &headers,
        selected.gateway_identity_headers,
    ))
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef,
    };
    use harw_session_store::{TriggerFence, TriggerKey};
    use harw_types::{NodeId, ProviderId, SessionId, TenantId};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn fixture() -> TestResult<(PersonalUiaRecord, Binding, TriggerSchedule)> {
        let owner = NodeId::try_from_str("local-origin")?;
        let record = PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: owner.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::from_str("team"),
                    user_id: "owner".to_owned(),
                },
                instance_id: AssistantInstanceId::parse("researcher")?,
            },
            coordinator_node: owner,
            coordinator_key: [1; 32],
            canonical_session: SessionId::from_str("canonical-chat"),
            definition: DefinitionRef {
                id: "researcher".to_owned(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"definition"),
            },
            config_revision: NonZeroU64::MIN,
            model_route: Some(PersonalUiaModelRoute {
                provider: ProviderId::from("reviewed-provider"),
                model: ModelId::from("reviewed-model"),
            }),
        };
        let binding = Binding {
            receipt: ContentDigest::of(b"receipt"),
            catalog_record: digest(&record)?,
            home_directory: (1, 2),
            profile: "default".to_owned(),
            profile_directory: (1, 3),
            instance: super::super::instance(&record, NonZeroU64::new(3).ok_or("test epoch")?),
            config_revision: record.config_revision,
            device: DeviceId::try_from_str("device-a")?,
            member_node: NodeId::try_from_str("device-node")?,
            member_pin: [2; 32],
            member_revision: 2,
            grant_revision: NonZeroU64::new(4).ok_or("test grant")?,
            grant_expiry: Timestamp::from_second(100)?,
            workspace_digest: "trust-digest".to_owned(),
            workspace_directory: (1, 2),
            route: record.model_route.clone().ok_or("test route")?,
            destination: ContentDigest::of(b"destination"),
            device_approval: None,
            memories: Vec::new(),
        };
        let schedule = TriggerSchedule {
            key: TriggerKey {
                tenant: record.instance.scope.tenant.clone(),
                instance: WorkId::from_str(record.instance.instance_id.as_str()),
                trigger: WorkId::from_str("once"),
            },
            fence: TriggerFence {
                owner_epoch: 3,
                grant_revision: 4,
                trigger_revision: 1,
            },
            source: binding.source()?,
            source_revision: record.config_revision.get(),
            approval: ContentDigest::of(b"approval"),
            due_at: Some(Timestamp::UNIX_EPOCH),
        };
        Ok((record, binding, schedule))
    }

    fn memory(fact: &str) -> WorkRecordRef {
        WorkRecordRef {
            space: "garden".into(),
            fact: fact.into(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"text"),
            grant_revision: NonZeroU64::MIN,
            expires_at: Timestamp::MAX,
        }
    }

    #[test]
    fn named_records_belong_to_the_commitment_and_no_older_worker_ignores_them() -> TestResult {
        /// The fields of a binding before records could be named.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct Older {
            receipt: ContentDigest,
            catalog_record: ContentDigest,
            home_directory: (u64, u64),
            profile: String,
            profile_directory: (u64, u64),
            instance: harw_protocol::uia::AssistantInstanceRef,
            config_revision: NonZeroU64,
            device: DeviceId,
            member_node: NodeId,
            member_pin: [u8; 32],
            member_revision: u64,
            grant_revision: NonZeroU64,
            grant_expiry: Timestamp,
            workspace_digest: String,
            workspace_directory: (u64, u64),
            route: PersonalUiaModelRoute,
            destination: ContentDigest,
            #[serde(default)]
            device_approval: Option<ItemId>,
        }

        let (_, binding, schedule) = fixture()?;
        let wire = serde_json::to_string(&binding)?;
        assert!(!wire.contains("memories"));
        serde_json::from_str::<Older>(&wire)?;
        let unnamed = binding.clone().with_memories(Vec::new())?;
        assert_eq!(serde_json::to_string(&unnamed)?, wire);
        assert_eq!(unnamed.source()?, schedule.source);

        let named = binding.clone().with_memories(vec![memory("water")])?;
        assert_ne!(named.source()?, schedule.source);
        assert!(serde_json::from_str::<Older>(&serde_json::to_string(&named)?).is_err());
        for change in [
            |record: &mut WorkRecordRef| record.revision = NonZeroU64::MAX,
            |record: &mut WorkRecordRef| record.grant_revision = NonZeroU64::MAX,
            |record: &mut WorkRecordRef| record.digest = ContentDigest::of(b"other"),
        ] {
            let mut record = memory("water");
            change(&mut record);
            let other = binding.clone().with_memories(vec![record])?;
            assert_ne!(other.source()?, named.source()?);
        }
        // A reviewed set is never extended or replaced.
        assert!(named.with_memories(vec![memory("shade")]).is_err());
        let twice = vec![memory("water"), memory("water")];
        assert!(binding.with_memories(twice).is_err());
        Ok(())
    }

    #[test]
    fn the_largest_set_of_records_fits_the_binding() -> TestResult {
        let root = tempfile::tempdir()?;
        let jobs = JobStore::new(root.path());
        let (_, binding, mut schedule) = fixture()?;
        let long = "a".repeat(58);
        let records: Vec<_> = (0..8)
            .map(|index| WorkRecordRef {
                space: format!("s{index}{long}"),
                fact: format!("f{index}{long}"),
                revision: NonZeroU64::MAX,
                digest: ContentDigest::of(b"text"),
                grant_revision: NonZeroU64::MAX,
                expires_at: Timestamp::MAX,
            })
            .collect();
        assert!(records.iter().all(|record| record.space.len() == 60));
        let approval = ItemId::try_from_str(format!("cycle-device-{}", ContentDigest::of(b"a")))?;
        let binding = binding
            .with_memories(records.clone())?
            .for_device(&approval)?;
        schedule.source = binding.source()?;
        let work = schedule.occurrence_id().ok_or("test occurrence")?;
        assert!(retained_memories(&jobs, &work)?.is_empty());
        binding.persist(&jobs, &schedule, &work)?;
        assert_eq!(retained_memories(&jobs, &work)?, records);
        // Room for longer names of profile, instance, route and workspace.
        let wire = serde_json::to_vec(&Prepared::read(&jobs, &work)?)?;
        assert!(wire.len() + 2048 <= MAX_BINDING_BYTES);
        Ok(())
    }

    #[test]
    fn a_busy_store_is_tried_again_without_spending_the_effect() -> TestResult {
        let attempt = |checks: Vec<Result<(), HostError>>, outcome: Result<u8, HostError>| {
            let mut checks = checks.into_iter();
            let runs = Cell::new(0);
            let mut effect = Some(|| {
                runs.set(runs.get() + 1);
                outcome
            });
            let result = retry_epoch_window(
                true,
                || {
                    let contended = Cell::new(false);
                    let checked = checks
                        .next()
                        .unwrap_or_else(|| Err(HostError::Busy("store".into())));
                    let result = checked_effect(&contended, checked, &mut effect);
                    if contended.get() {
                        Ok(None)
                    } else {
                        result.map(Some)
                    }
                },
                |_| {},
            );
            (result, runs.get())
        };
        let busy = || Err(HostError::Busy("store".into()));
        assert_eq!(attempt(vec![busy(), busy(), Ok(())], Ok(7)), (Ok(7), 1));

        // Lasting contention stays busy and never reads as withdrawn.
        let (result, runs) = attempt(Vec::new(), Ok(7));
        let error = result.err().ok_or("still busy")?;
        assert!(matches!(error, HostError::Busy(_)) && !source_withdrawn(&error));
        assert_eq!(runs, 0);

        // A withdrawal ends at once, and a busy effect is never repeated.
        let refused = Err(withdrawal(HostError::Revoked));
        let (result, runs) = attempt(vec![refused, Ok(())], Ok(7));
        assert!(result.is_err_and(|error| source_withdrawn(&error)));
        assert_eq!(runs, 0);
        let late = HostError::Busy("effect".into());
        assert_eq!(
            attempt(vec![Ok(()), Ok(())], Err(late.clone())),
            (Err(late), 1)
        );
        Ok(())
    }

    #[test]
    fn only_a_lasting_refusal_of_a_record_counts_as_withdrawn() {
        let flag = AtomicBool::new(false);
        for other in [
            HostError::Busy("store".into()),
            HostError::Storage("store".into()),
        ] {
            assert_eq!(withdrawal(other.clone()), other);
            note_withdrawal::<()>(&flag, &Err(other));
        }
        // The same kinds from another check of the work say nothing about it.
        note_withdrawal::<()>(&flag, &Err(HostError::Revoked));
        note_withdrawal::<()>(&flag, &Err(HostError::Denied("other".into())));
        note_withdrawal(&flag, &Ok(()));
        assert!(!flag.load(Ordering::Acquire));
        for lasting in [
            HostError::Denied("garden:water".into()),
            HostError::Revoked,
            HostError::NotFound,
        ] {
            let error = withdrawal(lasting);
            assert_eq!(error, HostError::Denied(SOURCE_WITHDRAWN.into()));
            note_withdrawal::<()>(&flag, &Err(error));
            assert!(flag.swap(false, Ordering::AcqRel));
        }
    }

    #[test]
    fn device_binding_cannot_be_stripped_or_substituted_on_reopen() -> TestResult {
        let (_, binding, mut schedule) = fixture()?;
        let work = schedule.occurrence_id().ok_or("test occurrence")?;
        let local = serde_json::to_value(&binding)?;
        assert!(local.get("device_approval").is_none());
        let local: Binding = serde_json::from_value(local)?;
        assert_eq!(local.source()?, schedule.source);

        let approval = ItemId::try_from_str(format!("cycle-device-{}", ContentDigest::of(b"a")))?;
        let other = ItemId::try_from_str(format!("cycle-device-{}", ContentDigest::of(b"b")))?;
        let delegated = binding.clone().for_device(&approval)?;
        schedule.source = delegated.source()?;
        let persisted = Prepared {
            schedule: schedule.clone(),
            binding: delegated,
        };
        persisted.validate(&work)?;
        for changed in [local, binding.for_device(&other)?] {
            let replaced = Prepared {
                schedule: schedule.clone(),
                binding: changed,
            };
            assert!(replaced.validate(&work).is_err());
        }
        Ok(())
    }

    #[test]
    fn immutable_execution_binding_reopens_only_for_the_reviewed_schedule() -> TestResult {
        let root = tempfile::tempdir()?;
        let jobs = JobStore::new(root.path());
        let (_, binding, schedule) = fixture()?;
        let work = schedule.occurrence_id().ok_or("test occurrence")?;
        assert!(Prepared::read(&jobs, &work).is_err());
        binding.clone().persist(&jobs, &schedule, &work)?;
        binding.clone().persist(&jobs, &schedule, &work)?;
        assert_eq!(
            Prepared::read(&jobs, &work)?.binding.source()?,
            schedule.source
        );
        let mut changed = binding.clone();
        changed.destination = ContentDigest::of(b"other destination");
        let mut different_review = schedule.clone();
        different_review.source = changed.source()?;
        assert!(changed.persist(&jobs, &different_review, &work).is_err());
        let mut revoked_version = schedule.clone();
        revoked_version.fence.grant_revision += 1;
        assert!(binding.persist(&jobs, &revoked_version, &work).is_err());
        assert_eq!(
            Prepared::read(&jobs, &work)?.binding.source()?,
            schedule.source
        );
        Ok(())
    }

    #[test]
    fn a_damaged_launch_binding_is_not_an_absent_one() -> TestResult {
        let root = tempfile::tempdir()?;
        let jobs = JobStore::new(root.path());
        let (_, binding, schedule) = fixture()?;
        let work = schedule.occurrence_id().ok_or("test occurrence")?;
        assert_eq!(cycle_trigger(&jobs, &work)?, None);
        assert!(!jobs.root().exists());
        binding.persist(&jobs, &schedule, &work)?;
        assert_eq!(
            cycle_trigger(&jobs, &work)?.as_ref(),
            Some(&schedule.key.trigger)
        );

        let damaged = WorkId::from_str("damaged");
        assert_eq!(cycle_trigger(&jobs, &damaged)?, None);
        RecordStore::<()>::create_ambient(jobs.root())?.write_sidecar_checked(
            SIDECARS,
            damaged.as_str(),
            b"{}",
            || Ok::<(), StoreError>(()),
        )?;
        assert!(cycle_trigger(&jobs, &damaged).is_err());
        Ok(())
    }

    #[test]
    fn only_the_observations_of_the_verified_attempt_are_read() -> TestResult {
        use harw_plan_bridge::{
            CYCLE_STORE_DIR, CauseCode, CycleAdmission, CycleCheckpoint, CycleLimits,
            CycleProposal, CycleRecord, CycleTargets, DeliveryState, IntentBinding,
            ObservationCategory, OutboxEntry, build_observation,
        };

        let root = tempfile::tempdir()?;
        let jobs = JobStore::new(root.path());
        let work = WorkId::from_str("cycle-1");
        let result = |epoch, sequence| -> TestResult<AssistantCycleResult> {
            Ok(AssistantCycleResult {
                attempt_epoch: NonZeroU64::new(epoch).ok_or("test epoch")?,
                sequence: NonZeroU64::new(sequence).ok_or("test sequence")?,
                verified_criteria: std::num::NonZeroU32::MIN,
                requires_owner_acceptance: true,
            })
        };
        assert!(finished_observations(&jobs, &work, result(1, 3)?).is_err());

        let admission = CycleAdmission::new(
            IntentBinding {
                id: "intent-cycle-1".to_owned(),
                revision: 1,
                digest: ContentDigest::of(b"intent"),
                predecessor: None,
                acceptance: std::collections::BTreeSet::from(["done".to_owned()]),
            },
            CycleLimits {
                max_transitions: 8,
                max_chain_depth: 1,
                max_spawn_depth: 1,
                max_parallel_segments: 2,
                max_stall_transitions: 3,
            },
            CycleTargets::default(),
        )
        .map_err(|_| "test admission")?;
        let sandbox =
            crate::runtime_jobs::job_sandbox(crate::runtime_jobs::JobEntry::Prompt, root.path())?;
        let initial = CycleCheckpoint::initial(&admission, sandbox.authority(), 1);
        let mut cycle = CycleRecord::new(work.as_str(), work.clone(), initial)?;
        cycle.checkpoint.fence.sequence = 3;
        for (index, epoch) in [(0, 1), (1, 2)] {
            let mut payload = build_observation(
                work.as_str(),
                cycle.checkpoint.fence,
                index,
                &cycle.checkpoint,
                &CycleProposal::Complete {},
                ObservationCategory::VerificationFailed,
                CauseCode::VerificationUnmet,
                &[],
            );
            payload.epoch = epoch;
            cycle.outbox.append(
                1,
                1,
                OutboxEntry {
                    key: payload.event_id.dedupe_key(),
                    epoch: 1,
                    sequence: 3,
                    payload,
                    state: DeliveryState::Pending,
                    materialization: None,
                },
            )?;
        }
        RecordStore::<CycleRecord>::create_ambient(&jobs.root().join(CYCLE_STORE_DIR))?
            .create(&cycle)?;

        for _ in 0..2 {
            let observed = finished_observations(&jobs, &work, result(1, 3)?)?;
            assert_eq!(observed.len(), 1);
            assert_eq!(observed[0].event_id.index, 0);
        }
        for (epoch, sequence) in [(1, 2), (1, 4), (2, 3)] {
            assert_eq!(
                finished_observations(&jobs, &work, result(epoch, sequence)?),
                Err(HostError::Revoked)
            );
        }

        // The same attempt yields nothing once the work named records.
        let (_, binding, mut schedule) = fixture()?;
        let binding = binding.with_memories(vec![memory("water")])?;
        schedule.source = binding.source()?;
        let named = schedule.occurrence_id().ok_or("test occurrence")?;
        binding.persist(&jobs, &schedule, &named)?;
        assert!(finished_observations(&jobs, &named, result(1, 3)?)?.is_empty());
        Ok(())
    }

    #[test]
    fn restart_preserves_catalog_binding_but_transfer_and_catalog_edits_do_not() -> TestResult {
        let (mut record, binding, _) = fixture()?;
        assert!(!same_coordinator(&binding, &record, NonZeroU64::MIN)?);
        let current = binding.instance.coordinator.epoch;
        let restarted = current.checked_add(1).ok_or("test restart")?;
        assert!(same_coordinator(&binding, &record, current)?);
        assert!(same_coordinator(&binding, &record, restarted)?);
        record.coordinator_key = [9; 32];
        assert!(!same_coordinator(&binding, &record, restarted)?);
        record.coordinator_key = binding.instance.coordinator.key_fingerprint;
        record.config_revision = NonZeroU64::new(2).ok_or("test config revision")?;
        assert!(!same_coordinator(&binding, &record, restarted)?);
        Ok(())
    }

    #[test]
    fn leased_recheck_reads_the_new_epoch_after_a_contended_restart_window() -> TestResult {
        let dir = tempfile::tempdir()?;
        let records = HostRecords::new(dir.path());
        let (record, binding, _) = fixture()?;
        let original = binding.instance.coordinator.epoch;
        for revision in 1..=original.get() {
            assert_eq!(records.next_epoch()?, revision);
        }
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(records.root().join(".epoch.lock"))?;
        lock.try_lock()?;
        let mut held = Some(lock);
        let mut checked = 0;
        let mut wait_count = 0;
        let accepted = retry_epoch_window(
            true,
            || {
                records
                    .try_with_current_durable_epoch(|epoch| {
                        checked += 1;
                        if same_coordinator(&binding, &record, epoch)? {
                            Ok(epoch)
                        } else {
                            Err(HostError::Revoked)
                        }
                    })?
                    .transpose()
            },
            |_| {
                wait_count += 1;
                drop(held.take());
                assert_eq!(records.next_epoch().ok(), original.get().checked_add(1));
            },
        )?;
        assert_eq!(accepted.get(), original.get() + 1);
        assert_eq!(checked, 1);
        assert_eq!(wait_count, 1);

        let mut waits = Vec::new();
        assert_eq!(
            retry_epoch_window::<()>(true, || Err(HostError::Revoked), |delay| waits.push(delay)),
            Err(HostError::Revoked)
        );
        assert!(waits.is_empty());
        assert!(matches!(
            retry_epoch_window::<()>(false, || Ok(None), |delay| waits.push(delay)),
            Err(HostError::Busy(_))
        ));
        assert!(waits.is_empty());
        assert!(matches!(
            retry_epoch_window::<()>(true, || Ok(None), |delay| waits.push(delay)),
            Err(HostError::Busy(_))
        ));
        assert_eq!(waits.iter().map(Duration::as_millis).sum::<u128>(), 150);
        Ok(())
    }

    #[tokio::test]
    async fn revoked_during_provider_call_drops_the_late_read_proposal() -> TestResult {
        use harw_core::{ConversationHistory, ModelResponse};
        use harw_extension_api::LoadedInstructions;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DelayedReadProposal {
            current: Arc<AtomicBool>,
            revoke_before_reply: bool,
        }

        impl ModelProvider for DelayedReadProposal {
            fn respond<'a>(&'a self, _request: ModelRequest) -> ModelFuture<'a> {
                Box::pin(async move {
                    assert!(self.current.load(Ordering::SeqCst));
                    if self.revoke_before_reply {
                        self.current.store(false, Ordering::SeqCst);
                    }
                    Ok(ModelResponse::text(
                        r#"{"kind":"advance","segments":[{"kind":"read","target":"readme"}]}"#,
                    ))
                })
            }
        }

        for revoke_before_reply in [false, true] {
            let current = Arc::new(AtomicBool::new(true));
            let provider = ResponseAdmission {
                model: Arc::new(DelayedReadProposal {
                    current: Arc::clone(&current),
                    revoke_before_reply,
                }),
                current: Arc::new(move || current.load(Ordering::SeqCst)),
            };
            let request = ModelRequest::new(
                LoadedInstructions {
                    system_prompt: String::new(),
                    fragments: Vec::new(),
                },
                Vec::new(),
                ConversationHistory::new(),
                Vec::new(),
            );
            let result = provider.respond(request).await;
            if revoke_before_reply {
                assert!(matches!(result, Err(ModelError::RequestFailed(_))));
            } else {
                assert!(result?.message.is_some());
            }
        }
        Ok(())
    }

    #[test]
    fn changing_the_endpoint_under_the_same_provider_name_changes_the_commitment() -> TestResult {
        let (_, binding, _) = fixture()?;
        let route = binding.route;
        let mut config = harw_config::ResolvedConfig::default();
        config.providers.insert(route.provider.as_str().to_owned(), serde_json::from_value(serde_json::json!({
            "name": route.provider.as_str(), "api": "openai-chat", "base_url": "http://127.0.0.1:31123/v1",
        }))?);
        config.models.insert(
            route.model.as_str().to_owned(),
            serde_json::from_value(serde_json::json!({
                "id": route.model.as_str(), "provider": route.provider.as_str(),
            }))?,
        );
        let before = destination(&config, &route)?;
        // The old ID-only map now names another provider. Only the reviewed
        // pair in the index can satisfy this route.
        let target = harw_config::ModelRef::new(route.provider.as_str(), route.model.as_str());
        let model = config.models.remove(route.model.as_str()).ok_or("test model")?;
        config.models.insert(
            route.model.as_str().to_owned(),
            serde_json::from_value(serde_json::json!({
                "id": route.model.as_str(), "provider": "other-provider",
            }))?,
        );
        assert!(destination(&config, &route).is_err());
        config.model_index.insert(
            target,
            harw_config::ModelEntry {
                effective: model.clone(),
                reported: model,
                own_fields: Default::default(),
                file: None,
            },
        );
        assert_eq!(before, destination(&config, &route)?);
        config
            .providers
            .get_mut(route.provider.as_str())
            .ok_or("test provider")?
            .base_url = "http://127.0.0.1:31124/v1".to_owned();
        assert_ne!(before, destination(&config, &route)?);
        let provider = config
            .providers
            .get_mut(route.provider.as_str())
            .ok_or("test provider")?;
        provider.allow_insecure_lan = true;
        provider.base_url = "http://10.0.0.5:31124/v1".to_owned();
        assert!(destination(&config, &route).is_err());
        config
            .providers
            .get_mut(route.provider.as_str())
            .ok_or("test provider")?
            .base_url = "https://10.0.0.5:31124/v1".to_owned();
        assert_ne!(before, destination(&config, &route)?);
        Ok(())
    }
}
