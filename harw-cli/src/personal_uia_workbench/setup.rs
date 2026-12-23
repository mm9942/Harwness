//! Explicit, read-only projection of an intact setup handoff. This reader
//! cannot invoke setup, refresh health, edit a note or request credentials.

mod automation;
mod notebook;
mod planning;
mod scheduling;
mod work;
#[cfg(test)]
pub(crate) use automation::automation_fixture;
#[cfg(test)]
pub(crate) use notebook::{notebook2_fixture, workbench_fixture};
#[cfg(test)]
pub(crate) use planning::planning_fixture;
#[cfg(test)]
pub(crate) use scheduling::scheduling_fixture;
pub(crate) use work::{ScheduledOutcome, ScheduledRun, ScheduledWork};

use std::{
    collections::HashMap,
    fs::File,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_knowledge::workbench::assistant::{Author, Note};
use harw_ops::workbench::agenda::{
    Action, Binding, ExpiryBucket, ExtendedHealth, HealthCheck, HealthReason, HealthState,
    Observation, Status,
};
use harw_protocol::{
    PortError,
    uia::{
        AssistantInstanceRef, AssistantSetupExpiry, AssistantSetupExtendedHealth,
        AssistantSetupHandoff, AssistantSetupHealth, AssistantSetupHealthCheck,
        AssistantSetupHealthReason, AssistantSetupHealthRow, AssistantSetupHealthState,
        AssistantSetupPlanState, AssistantSetupProposal, AssistantSetupStep, AssistantSetupStepId,
        AssistantSetupStepReason, AssistantSetupStepState, AssistantSetupSteps,
        AssistantSetupTopology, MAX_ASSISTANT_SETUP_STEPS,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantSetupProjection, AssistantSetupProvider,
    AssistantSetupStepsSource, HostError, SessionHost, membership::VerifiedUserMembership,
    uia_catalog::PersonalUiaRecord,
};
use harw_types::ContentDigest;
use jiff::Timestamp;

use crate::{
    personal_uia_grant::require_delegate_owner,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::load_profile,
    setup_cmd::graph::{self, PlanState, Reason, StepId, StepState, Topology},
};

use super::{
    Owner, Session, digest, notebook_binding, notebook_scope, setup_content, standing_approval,
    store::{Snapshot, State},
};

/// Kept in encrypted custody, outside the shared note text, agenda and
/// routing header. The enrollment digest includes the exact send grant.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    source: ContentDigest,
    enrollment: ContentDigest,
    authority: ContentDigest,
    proposal: AssistantSetupProposal,
}

impl Pending {
    pub(super) fn retain(&self, state: &State, now: Timestamp) -> bool {
        self.proposal.expires_at() > now
            && state
                .enrolled
                .iter()
                .any(|binding| binding.digest == self.enrollment)
            && latest(state).is_some_and(|(_, source)| source == self.source)
    }
}

fn authority(
    binding: &Binding,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
) -> Result<ContentDigest, HostError> {
    digest(&("harw.setup.proposal.owner/v1", binding, record, epoch))
}

/// The last field shares the step list with this enrollment, until the
/// enrollment is revoked.
#[derive(Clone)]
pub(crate) struct Transfer(
    pub ContentDigest,
    pub Option<AssistantSetupProposal>,
    pub bool,
);

impl From<ContentDigest> for Transfer {
    fn from(source: ContentDigest) -> Self {
        Self(source, None, false)
    }
}

impl Transfer {
    pub(super) fn approval(
        &self,
        note_proof: ContentDigest,
        owner: &Owner<'_>,
        binding: &Binding,
    ) -> Result<(ContentDigest, Option<Pending>), HostError> {
        let (proof, pending) = match &self.1 {
            None => (note_proof, None),
            Some(proposal) => {
                let pending = Pending {
                    source: self.0,
                    enrollment: binding.digest,
                    authority: authority(binding, owner.record, owner.epoch)?,
                    proposal: proposal.clone(),
                };
                let proof = digest(&("harw.setup.handoff.approval/v1", note_proof, &pending))?;
                (proof, Some(pending))
            }
        };
        if !self.2 {
            return Ok((proof, pending));
        }
        let proof = digest(&("harw.setup.handoff.steps/v1", proof, binding.digest))?;
        Ok((proof, pending))
    }
}

/// How long one observation answers. This also limits how often a remote
/// device can cause a local read.
const STEPS_REUSE: Duration = Duration::from_secs(15);
const RECHECK_REUSE: Duration = Duration::from_secs(5);

/// The local setup plan for the devices which may read it. Every read covers
/// the whole plan, because a step depends on the steps before it.
#[derive(Clone)]
struct StepReads {
    home: PathBuf,
    cache: Arc<Mutex<Option<(Instant, AssistantSetupSteps)>>>,
}

impl StepReads {
    fn new(home: &Path) -> Self {
        Self {
            home: home.to_owned(),
            cache: Arc::default(),
        }
    }
}

impl AssistantSetupStepsSource for StepReads {
    fn observe(&self, recheck: Option<AssistantSetupStepId>) -> AssistantSetupSteps {
        // Held during the read, so that parallel readers share its result.
        let Ok(mut cache) = self.cache.lock() else {
            return unknown_steps();
        };
        if let Some((read, steps)) = &*cache
            && reusable(read.elapsed(), recheck.is_some())
        {
            return steps.clone();
        }
        // The error text may name a path, so it is dropped.
        let steps = crate::setup_cmd::progress(&self.home)
            .ok()
            .and_then(|progress| shared_steps(&progress))
            .unwrap_or_else(unknown_steps);
        *cache = Some((Instant::now(), steps.clone()));
        steps
    }
}

fn reusable(age: Duration, recheck: bool) -> bool {
    age <= if recheck { RECHECK_REUSE } else { STEPS_REUSE }
}

fn unknown_steps() -> AssistantSetupSteps {
    AssistantSetupSteps {
        observed_at: Timestamp::now(),
        state: AssistantSetupPlanState::Unknown,
        topology: None,
        steps: Vec::new(),
    }
}

/// Codes and times only. The plan, its receipts and the native target stay
/// on this computer. None when the plan cannot be told apart from an error.
fn shared_steps(progress: &graph::Progress) -> Option<AssistantSetupSteps> {
    let observed_at = Timestamp::from_second(progress.observed_at_unix).ok()?;
    let state = match progress.state {
        PlanState::NotStarted => {
            return Some(AssistantSetupSteps {
                observed_at,
                state: AssistantSetupPlanState::NotStarted,
                topology: None,
                steps: Vec::new(),
            });
        }
        PlanState::Active => AssistantSetupPlanState::Active,
        PlanState::Complete => AssistantSetupPlanState::Complete,
        PlanState::Cancelled => AssistantSetupPlanState::Cancelled,
        PlanState::Stale => AssistantSetupPlanState::Stale,
    };
    if progress.steps.is_empty() || progress.steps.len() > MAX_ASSISTANT_SETUP_STEPS {
        return None;
    }
    let topology = match progress.topology? {
        Topology::ThisComputer => AssistantSetupTopology::ThisComputer,
        Topology::ThisComputerWithGateway => AssistantSetupTopology::ThisComputerWithGateway,
        Topology::PersonalAssistant => AssistantSetupTopology::PersonalAssistant,
        Topology::PersonalAssistantWithDevices => {
            AssistantSetupTopology::PersonalAssistantWithDevices
        }
    };
    Some(AssistantSetupSteps {
        observed_at,
        state,
        topology: Some(topology),
        steps: progress
            .steps
            .iter()
            .map(|step| AssistantSetupStep {
                id: step_id(step.id),
                required: step.required,
                state: step_state(step.state),
                reason: step.reason.map(step_reason),
                // A time which cannot be right is unknown.
                observed_at: step
                    .observed_at_unix
                    .and_then(|at| Timestamp::from_second(at).ok())
                    .filter(|at| *at <= observed_at),
            })
            .collect(),
    })
}

fn step_id(id: StepId) -> AssistantSetupStepId {
    match id {
        StepId::ProtectHome => AssistantSetupStepId::ProtectHome,
        StepId::Bootstrap => AssistantSetupStepId::Bootstrap,
        StepId::SelectModel => AssistantSetupStepId::SelectModel,
        StepId::SelectUia => AssistantSetupStepId::SelectUia,
        StepId::CheckProvider => AssistantSetupStepId::CheckProvider,
        StepId::CheckGateway => AssistantSetupStepId::CheckGateway,
        StepId::CheckDevice => AssistantSetupStepId::CheckDevice,
        StepId::Handoff => AssistantSetupStepId::Handoff,
        StepId::GatewayService => AssistantSetupStepId::GatewayService,
        StepId::OnionIdentity => AssistantSetupStepId::OnionIdentity,
        StepId::EnrollDevice => AssistantSetupStepId::EnrollDevice,
        StepId::DeviceMembership => AssistantSetupStepId::DeviceMembership,
        StepId::ProvisionAssistant => AssistantSetupStepId::ProvisionAssistant,
        StepId::MemorySpace => AssistantSetupStepId::MemorySpace,
        StepId::TrustProject => AssistantSetupStepId::TrustProject,
        StepId::ToolsMcp => AssistantSetupStepId::ToolsMcp,
        StepId::WebAccess => AssistantSetupStepId::WebAccess,
    }
}

fn step_state(state: StepState) -> AssistantSetupStepState {
    match state {
        StepState::Draft => AssistantSetupStepState::Draft,
        StepState::Preflight => AssistantSetupStepState::Preflight,
        StepState::AwaitingInput => AssistantSetupStepState::AwaitingInput,
        StepState::AwaitingApproval => AssistantSetupStepState::AwaitingApproval,
        StepState::Ready => AssistantSetupStepState::Ready,
        StepState::Running => AssistantSetupStepState::Running,
        StepState::Verifying => AssistantSetupStepState::Verifying,
        StepState::Verified => AssistantSetupStepState::Verified,
        StepState::Blocked => AssistantSetupStepState::Blocked,
        StepState::Failed => AssistantSetupStepState::Failed,
        StepState::Uncertain => AssistantSetupStepState::Uncertain,
        StepState::Skipped => AssistantSetupStepState::Skipped,
        StepState::Unsupported => AssistantSetupStepState::Unsupported,
    }
}

fn step_reason(reason: Reason) -> AssistantSetupStepReason {
    match reason {
        Reason::DependencyOpen => AssistantSetupStepReason::DependencyOpen,
        Reason::DependencySkipped => AssistantSetupStepReason::DependencySkipped,
        Reason::DependencyUnsupported => AssistantSetupStepReason::DependencyUnsupported,
        Reason::PlatformUnsupported => AssistantSetupStepReason::PlatformUnsupported,
        Reason::InputRequired => AssistantSetupStepReason::InputRequired,
        Reason::LocalCheckPending => AssistantSetupStepReason::LocalCheckPending,
        Reason::LocalCheckFailed => AssistantSetupStepReason::LocalCheckFailed,
        Reason::AlreadySatisfied => AssistantSetupStepReason::AlreadySatisfied,
        Reason::ReceiptOnly => AssistantSetupStepReason::ReceiptOnly,
        Reason::Drift => AssistantSetupStepReason::Drift,
        Reason::ProbeNegative => AssistantSetupStepReason::ProbeNegative,
        Reason::EffectObserved => AssistantSetupStepReason::EffectObserved,
        Reason::OutcomeUnknown => AssistantSetupStepReason::OutcomeUnknown,
        Reason::ReceiptUnavailable => AssistantSetupStepReason::ReceiptUnavailable,
    }
}

#[derive(Clone)]
pub(crate) struct Source {
    pub(crate) home: PathBuf,
    pub(crate) remote: PathBuf,
    pub(crate) profile: String,
    pub(crate) identity: (u64, u64),
    pub(crate) instance: AssistantInstanceRef,
    pub(crate) directory: Arc<File>,
}

pub(super) struct Opened<'a> {
    pub(super) session: Session<'a>,
    pub(super) snapshot: Snapshot,
    pub(super) binding: Binding,
    pub(super) scope: ContentDigest,
}

pub(crate) fn identity(file: &File) -> Result<(u64, u64), HostError> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

impl Source {
    pub(crate) fn current(&self) -> Result<(), HostError> {
        if harw_home::active_profile_name(&self.home) != self.profile
            || !matches!(self.remote.join("private-writer-v1").symlink_metadata(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(HostError::Revoked);
        }
        let remote = open_private(&self.remote)?;
        if identity(&remote)? != self.identity {
            return Err(HostError::Revoked);
        }
        let key = &self.instance.key;
        let slot = load_profile(&remote)?.slot(key).ok_or(HostError::Revoked)?;
        let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
        ensure_owned_directory(&state)?;
        let live = slot.open_root(&state, key)?;
        if identity(&live)? != identity(&self.directory)? {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    pub(super) fn open(
        &self,
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
    ) -> Result<Opened<'_>, HostError> {
        if !record.is_active()
            || record.instance != self.instance.key
            || record.coordinator_node != self.instance.coordinator.node
            || record.coordinator_key != self.instance.coordinator.key_fingerprint
            || Timestamp::now() >= expires_at
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        require_delegate_owner(&self.remote, member)?;
        let snapshot = Snapshot::capture(&self.directory)?;
        let scope = notebook_scope(record)?;
        let session = Session::existing(&self.directory, scope)?.ok_or(HostError::Revoked)?;
        let mut matches = session
            .state
            .enrolled
            .iter()
            .filter(|row| row.device == member.device);
        let selected = matches.next().ok_or(HostError::Revoked)?;
        let binding = notebook_binding(
            scope,
            selected.enrollment,
            &self.profile,
            self.identity,
            member,
            revision,
            expires_at,
        )?;
        if selected != &binding || matches.next().is_some() {
            return Err(HostError::Revoked);
        }
        snapshot.confirm(&self.directory)?;
        Ok(Opened {
            session,
            binding,
            snapshot,
            scope,
        })
    }

    fn project(
        &self,
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        revision: NonZeroU64,
        expires_at: Timestamp,
        reads: &StepReads,
    ) -> Result<AssistantSetupProjection, HostError> {
        let Opened {
            scope,
            session,
            binding,
            snapshot,
        } = self.open(record, member, revision, expires_at)?;
        let current = authority(&binding, record, self.instance.coordinator.epoch)?;
        let (handoff, until) = project(&session.state, scope, &binding, expires_at, current)?;
        // Only the approval is read under the notebook lock. The host asks
        // for the plan itself after it has released every lock.
        let steps = (handoff.is_some() && session.state.setup_steps.contains(&binding.digest))
            .then(|| Box::new(reads.clone()) as Box<dyn AssistantSetupStepsSource>);
        snapshot.confirm(&self.directory)?;
        if Timestamp::now() >= until {
            return Err(HostError::Revoked);
        }
        Ok(AssistantSetupProjection {
            handoff,
            steps,
            witness: Box::new(Witness {
                source: self.clone(),
                snapshot,
                until,
            }),
        })
    }
}

/// A missing handoff is an authorized empty read. An edited, archived or
/// deleted note, a reused note ID and a title copied by an owner do not count.
pub(super) fn latest(state: &State) -> Option<(&Note, ContentDigest)> {
    state
        .notes
        .search("setup", false)
        .into_iter()
        .filter_map(|note| {
            let Author::Setup { receipt } = &note.current.author else {
                return None;
            };
            (note.current.revision == 1
                && note.id.as_str() == format!("setup-{receipt}")
                && note.current.content.as_ref() == Some(&setup_content(*receipt)))
            .then_some((note, *receipt))
        })
        .max_by_key(|(note, _)| note.current.at)
}

/// The last recorded observation for the sending device. It starts no new
/// check. The caller holds the sender gate.
pub(crate) fn recorded_health(
    home: &Path,
    record: &PersonalUiaRecord,
    admission: &AssistantAdmission,
) -> Result<Option<AssistantSetupHealth>, HostError> {
    let profile = harw_home::active_profile_name(home);
    let remote = crate::session_serve_remote::remote_state_dir_for_profile(home, &profile)
        .map_err(|_| HostError::Revoked)?;
    let pinned = open_private(&remote)?;
    let instance = admission.instance().clone();
    let slot = load_profile(&pinned)?
        .slot(&instance.key)
        .ok_or(HostError::Revoked)?;
    let state = open_dir_at(pinned.as_fd(), Path::new(STORE))?;
    ensure_owned_directory(&state)?;
    let directory = Arc::new(slot.open_root(&state, &instance.key)?);
    let source = Source {
        home: home.to_owned(),
        remote,
        profile,
        identity: identity(&pinned)?,
        instance,
        directory,
    };
    let expires_at = admission.expires_at();
    let Opened {
        scope,
        session,
        binding,
        snapshot,
    } = source.open(
        record,
        admission.member(),
        admission.grant_revision(),
        expires_at,
    )?;
    let current = authority(&binding, record, source.instance.coordinator.epoch)?;
    let (handoff, until) = project(&session.state, scope, &binding, expires_at, current)?;
    snapshot.confirm(&source.directory)?;
    if Timestamp::now() >= until {
        return Err(HostError::Revoked);
    }
    Ok(handoff.and_then(|handoff| handoff.health))
}

fn project(
    state: &State,
    scope: ContentDigest,
    binding: &Binding,
    expires_at: Timestamp,
    current: ContentDigest,
) -> Result<(Option<AssistantSetupHandoff>, Timestamp), HostError> {
    let Some((note, receipt)) = latest(state) else {
        return Ok((None, expires_at));
    };
    let source = note.source().ok_or(HostError::Revoked)?;
    let now = Timestamp::now();
    let mut health: Option<AssistantSetupHealth> = None;
    let mut until = expires_at;
    for entry in &state.agenda.entries {
        if &entry.binding != binding
            || entry.plan.source != source
            || !matches!(&entry.plan.action, Action::SetupHealth { receipt: expected, .. }
                if *expected == receipt)
            || !matches!(entry.status, Status::Scheduled | Status::Finished)
            || now >= entry.plan.expires_at
        {
            continue;
        }
        if entry.approval != standing_approval(scope, binding, &entry.plan)?
            || entry.plan.expires_at > expires_at
        {
            return Err(HostError::Revoked);
        }
        // Never fall back to an older passing observation after a failed run.
        let Some(run) = entry.runs.last() else {
            continue;
        };
        let Observation::Setup(item) = &run.observation else {
            continue;
        };
        if item.receipt != receipt
            || item.observed_at < note.current.at
            || item.observed_at > run.completed_at
            || run.completed_at > now
        {
            return Err(HostError::Revoked);
        }
        if health
            .as_ref()
            .is_none_or(|old| old.observed_at < item.observed_at)
        {
            health = Some(AssistantSetupHealth {
                observed_at: item.observed_at,
                local_configuration_valid: item.local_configuration_valid,
                auth_file_private: item.auth_file_private,
                local_storage_ready: item.local_storage_ready,
                configured_model_available: item.configured_model_available,
                configured_uia_installed: item.configured_uia_installed,
                // The host leaves it out for a peer without the steps feature.
                extended: item.extended.as_ref().map(extended_health),
            });
            until = entry.plan.expires_at;
        }
    }
    let proposal = state
        .setup_proposal
        .as_ref()
        .filter(|pending| {
            pending.source == receipt
                && pending.enrollment == binding.digest
                && pending.authority == current
                && pending.proposal.expires_at() > now
        })
        .map(|pending| pending.proposal.clone());
    if let Some(item) = &proposal {
        until = until.min(item.expires_at());
    }
    Ok((
        Some(AssistantSetupHandoff {
            handed_off_at: note.current.at,
            health,
            proposal,
            steps: None,
        }),
        until,
    ))
}

/// The stored checks in the wire vocabulary. Neither side has a field for a
/// path, an address, a name or a time.
fn extended_health(stored: &ExtendedHealth) -> AssistantSetupExtendedHealth {
    AssistantSetupExtendedHealth {
        rows: stored
            .rows
            .iter()
            .map(|row| AssistantSetupHealthRow {
                check: health_check(row.check),
                state: health_state(row.state),
                reason: health_reason(row.reason),
            })
            .collect(),
        expires_within: stored.expires_within.map(|bucket| match bucket {
            ExpiryBucket::Days30 => AssistantSetupExpiry::Days30,
            ExpiryBucket::Days7 => AssistantSetupExpiry::Days7,
            ExpiryBucket::Day1 => AssistantSetupExpiry::Day1,
        }),
        latest_version: stored.latest_version.clone(),
    }
}

fn health_check(check: HealthCheck) -> AssistantSetupHealthCheck {
    use AssistantSetupHealthCheck as Wire;
    match check {
        HealthCheck::GatewayService => Wire::GatewayService,
        HealthCheck::LocalListener => Wire::LocalListener,
        HealthCheck::Update => Wire::Update,
        HealthCheck::AccessExpiry => Wire::AccessExpiry,
        HealthCheck::OnionIdentity => Wire::OnionIdentity,
        HealthCheck::Configuration => Wire::Configuration,
        HealthCheck::SetupSteps => Wire::SetupSteps,
    }
}

fn health_state(state: HealthState) -> AssistantSetupHealthState {
    use AssistantSetupHealthState as Wire;
    match state {
        HealthState::Pass => Wire::Pass,
        HealthState::Warn => Wire::Warn,
        HealthState::Fail => Wire::Fail,
        HealthState::Unknown => Wire::Unknown,
        HealthState::Absent => Wire::Absent,
    }
}

fn health_reason(reason: HealthReason) -> AssistantSetupHealthReason {
    use AssistantSetupHealthReason as Wire;
    match reason {
        HealthReason::Running => Wire::Running,
        HealthReason::Stopped => Wire::Stopped,
        HealthReason::NotInstalled => Wire::NotInstalled,
        HealthReason::ForeignService => Wire::ForeignService,
        HealthReason::Listening => Wire::Listening,
        HealthReason::NotListening => Wire::NotListening,
        HealthReason::NotConfigured => Wire::NotConfigured,
        HealthReason::UpToDate => Wire::UpToDate,
        HealthReason::UpdateAvailable => Wire::UpdateAvailable,
        HealthReason::UpdateDismissed => Wire::UpdateDismissed,
        HealthReason::NotChecked => Wire::NotChecked,
        HealthReason::Stale => Wire::Stale,
        HealthReason::OtherChannel => Wire::OtherChannel,
        HealthReason::CheckFailed => Wire::CheckFailed,
        HealthReason::NoExpiry => Wire::NoExpiry,
        HealthReason::NotSoon => Wire::NotSoon,
        HealthReason::ExpiresSoon => Wire::ExpiresSoon,
        HealthReason::Ready => Wire::Ready,
        HealthReason::Managed => Wire::Managed,
        HealthReason::Incomplete => Wire::Incomplete,
        HealthReason::Unchanged => Wire::Unchanged,
        HealthReason::Drifted => Wire::Drifted,
        HealthReason::NoPlan => Wire::NoPlan,
        HealthReason::Settled => Wire::Settled,
        HealthReason::StepRunning => Wire::StepRunning,
        HealthReason::StepFailed => Wire::StepFailed,
        HealthReason::StepUncertain => Wire::StepUncertain,
        HealthReason::Unreadable => Wire::Unreadable,
    }
}

pub(super) struct Witness {
    pub(super) source: Source,
    pub(super) snapshot: Snapshot,
    pub(super) until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.source.current().map_err(|_| PortError::Revoked)?;
        let _held = self
            .snapshot
            .hold(&self.source.directory)
            .map_err(|_| PortError::Revoked)?;
        if Timestamp::now() >= self.until {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

struct Fleet(HashMap<AssistantInstanceRef, Source>, StepReads);

impl AssistantSetupProvider for Fleet {
    fn read_setup(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
    ) -> Result<AssistantSetupProjection, HostError> {
        self.0
            .get(admission.instance())
            .ok_or(HostError::Revoked)?
            .project(
                record,
                admission.member(),
                admission.grant_revision(),
                admission.expires_at(),
                &self.1,
            )
    }
}

fn fleet(
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
) -> Result<Fleet, HostError> {
    let mut sources = HashMap::new();
    let identity = identity(pinned)?;
    for (instance, directory) in instances {
        let source = Source {
            home: home.to_owned(),
            remote: remote.to_owned(),
            profile: profile.to_owned(),
            identity,
            instance: instance.clone(),
            directory,
        };
        if sources.insert(instance, source).is_some() {
            return Err(HostError::Revoked);
        }
    }
    Ok(Fleet(sources, StepReads::new(home)))
}

pub(crate) fn install(
    host: &SessionHost,
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
) -> Result<(), HostError> {
    let provider = Arc::new(fleet(home, remote, pinned, profile, instances)?);
    host.install_persistent_uia_setup(provider.clone())?;
    host.install_persistent_uia_planning(provider.clone())?;
    host.install_persistent_uia_scheduling(provider.clone())?;
    host.install_persistent_uia_workbench(provider)
}

/// Mounted on its own, so that a failure only disables this kind.
pub(crate) fn install_automation(
    host: &SessionHost,
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
) -> Result<(), HostError> {
    host.install_persistent_uia_automation(Arc::new(fleet(
        home, remote, pinned, profile, instances,
    )?))
}

#[cfg(test)]
pub(crate) fn fixture(
    home: &Path,
    target: &crate::personal_uia_grant::Target,
) -> Result<AssistantSetupProjection, HostError> {
    super::authorized_owner(home, target, None, |owner| {
        Source {
            home: home.to_owned(),
            remote: target.remote_dir().to_owned(),
            profile: target.profile_name().to_owned(),
            identity: target.directory_identity()?,
            instance: AssistantInstanceRef {
                key: owner.record.instance.clone(),
                coordinator: harw_protocol::uia::CoordinatorRef {
                    node: owner.record.coordinator_node.clone(),
                    key_fingerprint: owner.record.coordinator_key,
                    epoch: owner.epoch,
                },
            },
            directory: Arc::new(owner.dir.try_clone()?),
        }
        .project(
            owner.record,
            target.member(),
            owner.grant.revision,
            owner.grant.expires_at,
            &StepReads::new(home),
        )
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod step_tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn row(id: StepId, state: StepState, reason: Option<Reason>) -> graph::StepProgress {
        graph::StepProgress {
            id,
            required: true,
            state,
            reason,
            depends_on: &[],
            native_target: "private native target",
            receipt_id: Some(ContentDigest::of(b"private receipt")),
            observed_at_unix: None,
            evidence: None,
        }
    }

    fn progress(state: PlanState, steps: Vec<graph::StepProgress>) -> graph::Progress {
        graph::Progress {
            version: 1,
            state,
            observed_at_unix: 20,
            plan: Some(ContentDigest::of(b"private plan")),
            topology: Some(Topology::ThisComputer),
            revision: Some(3),
            created_at_unix: Some(10),
            counts: None,
            next: None,
            steps,
        }
    }

    #[test]
    fn only_codes_and_plausible_times_leave_this_computer() -> TestResult {
        let mut past = row(StepId::ProtectHome, StepState::Verified, None);
        past.observed_at_unix = Some(15);
        let mut future = row(StepId::Bootstrap, StepState::Ready, Some(Reason::Drift));
        future.observed_at_unix = Some(21);
        let shared =
            shared_steps(&progress(PlanState::Active, vec![past, future])).ok_or("steps")?;
        assert_eq!(shared.required_done(), Some((1, 2)));
        assert_eq!(
            serde_json::to_value(&shared)?,
            serde_json::json!({
                "observed_at":"1970-01-01T00:00:20Z", "state":"active", "topology":"this_computer",
                "steps":[
                    {"id":"protect_home", "required":true, "state":"verified",
                     "observed_at":"1970-01-01T00:00:15Z"},
                    {"id":"bootstrap", "required":true, "state":"ready", "reason":"drift"},
                ],
            })
        );
        Ok(())
    }

    #[test]
    fn a_missing_plan_and_an_unreadable_plan_stay_distinct() {
        let empty =
            shared_steps(&progress(PlanState::NotStarted, Vec::new())).map(|steps| steps.state);
        assert_eq!(empty, Some(AssistantSetupPlanState::NotStarted));
        assert!(shared_steps(&progress(PlanState::Active, Vec::new())).is_none());
        let mut unplaced = progress(
            PlanState::Active,
            vec![row(StepId::Bootstrap, StepState::Ready, None)],
        );
        unplaced.topology = None;
        assert!(shared_steps(&unplaced).is_none());
        let unknown = unknown_steps();
        assert_eq!(unknown.state, AssistantSetupPlanState::Unknown);
        assert!(unknown.required_done().is_none() && unknown.steps.is_empty());
    }

    #[test]
    fn a_recheck_reads_again_sooner_but_not_at_once() {
        for (seconds, plain, recheck) in [(0, true, true), (5, true, true), (6, true, false)] {
            let age = Duration::from_secs(seconds);
            assert_eq!(reusable(age, false), plain);
            assert_eq!(reusable(age, true), recheck);
        }
        assert!(!reusable(Duration::from_secs(16), false));
    }

    #[test]
    fn a_reused_result_keeps_its_own_observation_time() -> TestResult {
        let home = tempfile::tempdir()?;
        let reads = StepReads::new(home.path());
        let mut kept = unknown_steps();
        kept.observed_at = Timestamp::UNIX_EPOCH;
        *reads.cache.lock().map_err(|_| "cache")? = Some((Instant::now(), kept));
        let again = reads
            .clone()
            .observe(Some(AssistantSetupStepId::ProtectHome));
        assert_eq!(again.observed_at, Timestamp::UNIX_EPOCH);
        Ok(())
    }

    #[test]
    fn every_shown_command_is_one_the_operator_can_enter() -> TestResult {
        use clap::{Parser as _, ValueEnum as _};
        let receipt = ContentDigest::of(b"receipt").to_string();
        let plan = AssistantSetupSteps {
            state: AssistantSetupPlanState::Active,
            ..unknown_steps()
        };
        for id in StepId::value_variants() {
            let step = AssistantSetupStep {
                id: step_id(*id),
                required: true,
                state: AssistantSetupStepState::Ready,
                reason: None,
                observed_at: None,
            };
            let command = plan.command_for(&step).ok_or("operator command")?;
            let command = command.replace("BOOTSTRAP", &receipt);
            crate::cli::Cli::try_parse_from(command.split(' '))?;
        }
        Ok(())
    }
}
