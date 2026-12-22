//! Explicit owner team actions, bounded local evidence verification and
//! analysis or review work of one assistant for another.

use std::{
    cell::Cell,
    ffi::OsStr,
    fs::File,
    io::Read,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use clap::{Args, Subcommand};
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, atomic::write_atomic_at_checked,
    ensure_owned_directory, ensure_private_regular, open_beneath, open_nofollow,
};
use harw_job_store::StoreError;
use harw_plan::{
    FilePlanStore, Plan, PlanId, PlanNodeKind, PlanNodeStatus, PlanToolConfig, RevisionId, TaskId,
};
use harw_plan_bridge::team_contribution::{
    ApprovedArtifact, ApprovedArtifactReader, ArtifactRead, ContributionReceipt,
    ContributionRequest, ContributionStatus, MAX_ARTIFACT_BYTES, PeerReadGrant, TeamAuthority,
    TeamContributionStore, TeamError, TeamLimit, TeamPeer, TeamResult,
};
use harw_protocol::uia::AssistantScope;
use harw_session_host::{HostError, record::RecordStore, uia_catalog::PersonalUiaRecord};
use harw_types::{ApprovalActor, Clock, ContentDigest, DeviceId, SystemClock};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::Target,
    personal_uia_provision::{open_private, private_child},
};

const MAX_SPEC_BYTES: u32 = 24 * 1024;
const WORK_PAUSED: &str = "New work is paused for one of the selected assistants, or its state is unreadable. Nothing was started.";
/// Pause between attempts while another process holds the owner's locks.
const RETRY_PAUSE: Duration = Duration::from_millis(250);

mod compare;
pub(crate) mod contribution;
pub(crate) mod groups;
#[cfg(feature = "onion-internal-probe")]
pub(crate) mod peer;
mod planning;
pub(crate) mod requests;

#[derive(Args, Debug)]
pub struct UiaTeamArgs {
    /// Existing enrolled device for the owner invoking this local command.
    #[arg(long)]
    pub(crate) device: String,
    #[command(subcommand)]
    command: TeamCommand,
}

#[derive(Subcommand, Debug)]
enum TeamCommand {
    /// Governed, attempt-bound work on an independently approved Internal node.
    #[cfg(feature = "onion-internal-probe")]
    Peer(peer::PeerArgs),
    /// Create, change and list durable teams of your assistants.
    Group(groups::GroupArgs),
    /// Release team management to this enrolled device, or withdraw it.
    Share(groups::ShareArgs),
    /// Let one assistant ask another by itself, within existing grants.
    Request(requests::RequestArgs),
    /// Suggest, approve and prove the steps of a team's shared plan.
    Plan(planning::PlanArgs),
    /// Give one task to several assistants and compare their answers.
    Compare(compare::CompareArgs),
    /// Authorize, revise or revoke one exact read-only contribution.
    ///
    /// With `work` terms the recipient's own model may analyse or review the
    /// named artifacts once, without tools and within these limits.
    Grant {
        /// Exact owner-reviewed PeerReadGrant JSON.
        #[arg(long)]
        spec: PathBuf,
        /// Expected preceding grant revision. Omit only when creating it.
        #[arg(long)]
        expected: Option<NonZeroU64>,
    },
    /// Publish exactly the shared bytes named in a current owner grant.
    ///
    /// A grant with several artifacts needs one call for each of them.
    Publish {
        #[arg(long)]
        spec: PathBuf,
        /// File explicitly provided as shared evidence by the owner.
        #[arg(long)]
        from: PathBuf,
    },
    /// Admit the check of one shared artifact for the selected assistant pair,
    /// or the analysis or review that the request describes.
    ///
    /// The work runs as a background job and its work ID is returned. Repeat
    /// the same request to resume a job that has not started, and use
    /// `receipt` to read its outcome. This is refused while new work is paused
    /// for either assistant. A contribution which has not started can be
    /// repeated after new work is resumed.
    Contribute {
        /// Exact ContributionRequest JSON for the designated plan step.
        #[arg(long)]
        spec: PathBuf,
    },
    /// Perform one already admitted contribution. Started by `contribute`.
    #[command(hide = true)]
    Run {
        #[arg(long)]
        spec: PathBuf,
    },
    /// Perform one admitted analysis or review. Started by `contribute`.
    #[command(hide = true)]
    Work {
        /// Assistant that asked for the work.
        #[arg(long)]
        instance: String,
        #[arg(long)]
        team: String,
        /// Handle of the stored contribution.
        #[arg(long)]
        contribution: String,
    },
    /// Cancel one contribution and return its durable receipt.
    ///
    /// This also stops an admitted job. Once its read has started, the
    /// reservation stays charged. A finished contribution keeps its outcome.
    Cancel {
        /// Exact current PeerReadGrant JSON for the selected pair.
        #[arg(long)]
        grant: PathBuf,
        /// Exact ContributionRequest JSON, including any narrower byte limit.
        #[arg(long)]
        spec: PathBuf,
    },
    /// Read the receipt without starting or repeating a contribution.
    Receipt {
        #[arg(long)]
        spec: PathBuf,
    },
}

#[derive(PartialEq, Eq)]
struct TeamSelection {
    issuer: TeamPeer,
    recipient: TeamPeer,
    project: String,
    plan: PlanId,
    revision: RevisionId,
    step: TaskId,
}

impl From<&PeerReadGrant> for TeamSelection {
    fn from(grant: &PeerReadGrant) -> Self {
        Self {
            issuer: grant.issuer.clone(),
            recipient: grant.recipient.clone(),
            project: grant.project.clone(),
            plan: grant.plan_id.clone(),
            revision: grant.plan_revision,
            step: grant.step.clone(),
        }
    }
}

impl From<&ContributionRequest> for TeamSelection {
    fn from(request: &ContributionRequest) -> Self {
        Self {
            issuer: request.issuer.clone(),
            recipient: request.recipient.clone(),
            project: request.project.clone(),
            plan: request.plan_id.clone(),
            revision: request.plan_revision,
            step: request.step.clone(),
        }
    }
}

enum TeamOperation {
    Grant(PeerReadGrant, Option<NonZeroU64>),
    Publish(PeerReadGrant, PathBuf),
    /// The limit applies to analysis and review work only.
    Contribute(ContributionRequest, Option<TeamLimit>),
    Run(ContributionRequest),
    Cancel(Box<PeerReadGrant>, ContributionRequest),
    Receipt(ContributionRequest),
}

impl TeamOperation {
    fn from_args(command: TeamCommand) -> Result<Self, String> {
        Ok(match command {
            TeamCommand::Grant { spec, expected } => Self::Grant(read_spec(&spec)?, expected),
            TeamCommand::Publish { spec, from } => Self::Publish(read_spec(&spec)?, from),
            TeamCommand::Contribute { spec } => Self::Contribute(read_spec(&spec)?, None),
            TeamCommand::Run { spec } => Self::Run(read_spec(&spec)?),
            TeamCommand::Cancel { grant, spec } => {
                Self::Cancel(Box::new(read_spec(&grant)?), read_spec(&spec)?)
            }
            TeamCommand::Receipt { spec } => Self::Receipt(read_spec(&spec)?),
            #[cfg(feature = "onion-internal-probe")]
            TeamCommand::Peer(_) => return Err("Peer work requires its own admission.".into()),
            TeamCommand::Group(_)
            | TeamCommand::Share(_)
            | TeamCommand::Request(_)
            | TeamCommand::Plan(_)
            | TeamCommand::Compare(_) => {
                return Err("Team management is not a contribution.".into());
            }
            TeamCommand::Work { .. } => {
                return Err("Stored work is selected by its handle.".into());
            }
        })
    }

    fn selection(&self) -> TeamSelection {
        match self {
            Self::Grant(grant, _) | Self::Publish(grant, _) => grant.into(),
            Self::Contribute(request, _)
            | Self::Run(request)
            | Self::Cancel(_, request)
            | Self::Receipt(request) => request.into(),
        }
    }

    /// Locks are only tried, never awaited. Repeating a run or a stop cannot
    /// repeat a read, because only an entry without a started read is run.
    fn attempts(&self) -> u32 {
        match self {
            Self::Run(_) => 40,
            Self::Cancel(..) => 5,
            _ => 1,
        }
    }
}

pub(crate) fn execute(global: &GlobalArgs, args: UiaTeamArgs) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let profile = harw_home::active_profile_name(&home);
    if global
        .profile
        .as_deref()
        .is_some_and(|requested| requested != profile)
    {
        return Err("Team commands use the profile selected by the local gateway.".into());
    }
    let device =
        DeviceId::try_from_str(&args.device).map_err(|_| "Invalid enrolled owner device.")?;
    let (operation, worker_spec) = match args.command {
        #[cfg(feature = "onion-internal-probe")]
        TeamCommand::Peer(command) => {
            return peer::execute(global, &home, &profile, &device, command);
        }
        TeamCommand::Group(command) => {
            return groups::execute(global, &home, &profile, &device, command);
        }
        TeamCommand::Share(command) => {
            return groups::share(global, &home, &profile, &device, command);
        }
        TeamCommand::Request(command) => {
            return requests::execute(global, &home, &profile, &device, command);
        }
        // An approved step continues below exactly like `contribute`.
        TeamCommand::Plan(command) => {
            match planning::execute(global, &home, &profile, &device, command)? {
                Some(request) => (TeamOperation::Contribute(request, None), None),
                None => return Ok(()),
            }
        }
        TeamCommand::Compare(command) => {
            return compare::execute(global, &home, &profile, &device, command);
        }
        TeamCommand::Work {
            instance,
            team,
            contribution,
        } => {
            let selected = contribution::Selected {
                instance: &instance,
                team: &team,
                contribution: contribution
                    .parse()
                    .map_err(|_| "Invalid contribution handle.")?,
            };
            return contribution::execute(&home, &profile, &device, &selected);
        }
        command => {
            let worker_spec = match &command {
                TeamCommand::Contribute { spec } => Some(spec.clone()),
                _ => None,
            };
            (TeamOperation::from_args(command)?, worker_spec)
        }
    };
    let output = perform(&home, &profile, &device, operation, worker_spec.as_deref())?;
    let text = serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text, output)
}

/// Perform one operation of the selected pair in the current project and
/// return what the owner is shown. Admitted work gets its worker here.
fn perform(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    mut operation: TeamOperation,
    worker_spec: Option<&Path>,
) -> Result<Value, String> {
    let selection = operation.selection();
    let plans = open_team_plan(home, profile, &selection.project)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let (issuer, recipient) = runtime.block_on(async {
        tokio::try_join!(
            Target::open(
                home,
                device,
                Some(selection.issuer.instance.key.instance_id.as_str())
            ),
            Target::open(
                home,
                device,
                Some(selection.recipient.instance.key.instance_id.as_str())
            ),
        )
    })?;
    if issuer.profile_name() != profile || recipient.profile_name() != profile {
        return Err("The local gateway profile changed.".into());
    }
    if let TeamOperation::Contribute(request, limit) = &mut operation
        && request.work.is_some()
    {
        if recipient.record().model_route.is_none() {
            return Err("The recipient has no model of its own for this work.".into());
        }
        *limit =
            groups::team_limit(&issuer, &request.team_id).map_err(|error| error.to_string())?;
    }
    let records = RecordStore::new(&issuer.remote_dir().join("host"));
    let authority = LocalOwner {
        issuer: &issuer,
        recipient: &recipient,
        records,
        plans: &plans,
        selection,
        starting: matches!(
            &operation,
            TeamOperation::Contribute(..) | TeamOperation::Run(_)
        ),
        receipt_only: matches!(&operation, TeamOperation::Receipt(_)),
    };
    let creates_ledger = matches!(&operation, TeamOperation::Grant(..));
    // An admitted contribution can still be stopped after a coordinator
    // restart. Each effect checks its own epoch again.
    let earlier_epoch = authority.receipt_only || matches!(&operation, TeamOperation::Cancel(..));
    // Only called while the authority holds the catalog lock on both records.
    let open = || issuer.require_new_work().is_ok() && recipient.require_new_work().is_ok();
    let mut output = with_retry(operation.attempts(), || {
        let storage = authority.with_epoch(false, earlier_epoch, || {
            team_storage(&issuer, creates_ledger)
        })?;
        run(&operation, &storage, &authority, device, &open)
    })
    .map_err(|error| error.to_string())?
    .ok_or(WORK_PAUSED)?;
    // Every lock is released here, so the worker does not wait for this call.
    // The job is already durable. A failed start leaves it admitted.
    let admitted = output["status"]["state"] == "admitted";
    if let TeamOperation::Contribute(request, _) = &operation
        && request.work.is_some()
    {
        if admitted {
            let storage = team_storage(&issuer, false).map_err(|error| error.to_string())?;
            let project_root = std::env::current_dir().map_err(|error| error.to_string())?;
            let place = contribution::Launch {
                home,
                remote_dir: issuer.remote_dir(),
                profile,
                device,
                project_root: &project_root,
            };
            output["worker"] = json!(contribution::launch(&place, &storage.store, request));
        }
    } else if let Some(spec) = worker_spec
        && admitted
    {
        let started = worker_command(home, profile, device, spec)
            .and_then(|mut command| command.spawn())
            .is_ok();
        output["worker"] = json!(if started { "started" } else { "not_started" });
    }
    // The owner sees which model destination receives the artifacts.
    if let TeamOperation::Grant(grant, _) = &operation
        && grant.work.is_some()
    {
        output["recipient_model"] = json!(recipient.record().model_route);
    }
    Ok(output)
}

fn with_retry<T>(attempts: u32, mut operation: impl FnMut() -> TeamResult<T>) -> TeamResult<T> {
    for _ in 1..attempts {
        match operation() {
            Err(TeamError::Denied | TeamError::Storage(StoreError::Contended { .. })) => {
                std::thread::sleep(RETRY_PAUSE);
            }
            result => return result,
        }
    }
    operation()
}

/// The worker inherits the project directory, which the plan check needs.
fn worker_command(
    home: &Path,
    profile: &str,
    device: &DeviceId,
    spec: &Path,
) -> std::io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--home")
        .arg(home)
        .args(["--profile", profile, "uia", "team", "--device"])
        .arg(device.as_str())
        .args(["run", "--spec"])
        .arg(spec)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    harw_job_runtime::detached::detach_command(&mut command);
    Ok(command)
}

fn open_team_plan(
    home: &Path,
    profile: &str,
    required_project: &str,
) -> Result<FilePlanStore, String> {
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    open_plan_at(home, profile, &cwd, required_project)
}

/// The durable team plans of the project around `root`, which must have
/// exactly the required key.
fn open_plan_at(
    home: &Path,
    profile: &str,
    root: &Path,
    required_project: &str,
) -> Result<FilePlanStore, String> {
    let (path, config) = plan_location(home, profile, root, required_project)?;
    FilePlanStore::with_config(&path, config).map_err(|error| error.to_string())
}

/// Where [`open_plan_at`] finds the plans. It opens and locks nothing.
fn plan_location(
    home: &Path,
    profile: &str,
    root: &Path,
    required_project: &str,
) -> Result<(PathBuf, PlanToolConfig), String> {
    let project =
        harw_home::project::discover_project(root, &[]).map_err(|error| error.to_string())?;
    let project_key = harw_home::project::project_key(&project.root);
    if required_project != project_key {
        return Err(format!(
            "Team specification requires the current project key {project_key}."
        ));
    }
    let layers = harw_home::paths::config_layers_report_at_profile(home, profile, root)
        .map_err(|error| error.to_string())?;
    if layers.untrusted_repo.is_some() {
        return Err("The project's Harwness directory is unavailable to the owner team.".into());
    }
    let configured =
        harw_config::discover_config(&layers.layers).map_err(|error| error.to_string())?;
    let plan_config = crate::plan_tool_config_from_section(&configured.harness.tools.plan)?;
    let project_home = harw_home::project::ProjectHome::at(&project);
    let plan_path = project_home.plans_dir().join(crate::DEFAULT_PLAN_SPACE);
    if !plan_config.persist || !plan_path.is_dir() {
        return Err("The current project has no durable team plan store.".into());
    }
    Ok((plan_path, plan_config))
}

struct LocalOwner<'a> {
    issuer: &'a Target,
    recipient: &'a Target,
    records: RecordStore,
    plans: &'a FilePlanStore,
    selection: TeamSelection,
    starting: bool,
    receipt_only: bool,
}

impl LocalOwner<'_> {
    fn with_current<T>(
        &self,
        starting: bool,
        operation: impl FnOnce() -> TeamResult<T>,
    ) -> TeamResult<T> {
        self.with_epoch(starting, self.receipt_only, operation)
    }

    fn with_epoch<T>(
        &self,
        starting: bool,
        earlier_epoch: bool,
        operation: impl FnOnce() -> TeamResult<T>,
    ) -> TeamResult<T> {
        let selection = &self.selection;
        self.issuer
            .with_current_team_pair(self.recipient, |catalog, issuer, recipient| {
                if !matches_record(&selection.issuer, issuer)
                    || !matches_record(&selection.recipient, recipient)
                    || (!self.receipt_only && (!issuer.is_active() || !recipient.is_active()))
                    || selection.issuer.instance.coordinator
                        != selection.recipient.instance.coordinator
                {
                    return Err(HostError::Revoked);
                }
                with_team_epoch(
                    self.issuer.remote_dir(),
                    &self.records,
                    selection.issuer.instance.coordinator.epoch,
                    earlier_epoch,
                    || {
                        catalog.with_exact_records(&[issuer, recipient], || {
                            let status = self
                                .plans
                                .with_exact_revision(&selection.plan, selection.revision, |plan| {
                                    check_plan_step(plan, selection, starting)?;
                                    operation()
                                })
                                .map_err(|_| HostError::Revoked)?;
                            Ok(status)
                        })
                    },
                )
            })
            .map_err(|_| TeamError::Denied)?
    }
}

impl TeamAuthority for LocalOwner<'_> {
    fn with_current_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if self.selection != TeamSelection::from(grant) {
            return Err(TeamError::Denied);
        }
        self.with_current(false, || operation(&SystemClock))
    }

    fn with_current_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if self.selection != TeamSelection::from(request) {
            return Err(TeamError::Denied);
        }
        // This is the authenticated local owner acting for the selected pair.
        self.with_current(self.starting, || operation(&SystemClock))
    }

    fn with_settling_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if self.selection != TeamSelection::from(grant) {
            return Err(TeamError::Denied);
        }
        // Both instances must still be active and current. Only the epoch of
        // the original admission may be older, and nothing is started here.
        self.with_epoch(false, true, || operation(&SystemClock))
    }

    fn with_running_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if self.selection != TeamSelection::from(request) {
            return Err(TeamError::Denied);
        }
        // The lease proves the attempt. A restarted gateway or a plan step
        // that moved on meanwhile does not void it, a changed plan does.
        self.with_epoch(false, true, || operation(&SystemClock))
    }
}

/// Owner authority for an operation that can start work. While new work is
/// paused it refuses ahead of the ledger lock, so nothing is reserved or read.
struct NewWork<'a, A> {
    authority: &'a A,
    /// Whether both instances accept new work. Only called while the wrapped
    /// authority holds the catalog lock over both records.
    open: &'a dyn Fn() -> bool,
    held: Cell<bool>,
}

impl<A: TeamAuthority> TeamAuthority for NewWork<'_, A> {
    fn with_current_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        self.authority.with_current_owner(grant, operation)
    }

    fn with_current_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        self.authority.with_current_peer(request, |clock| {
            if (self.open)() {
                operation(clock)
            } else {
                self.held.set(true);
                Err(TeamError::Denied)
            }
        })
    }

    fn with_settling_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        self.authority.with_settling_owner(grant, operation)
    }

    /// A pause concerns new work only.
    fn with_running_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        self.authority.with_running_peer(request, operation)
    }
}

fn with_team_epoch<T>(
    remote: &Path,
    records: &RecordStore,
    requested: NonZeroU64,
    earlier_epoch: bool,
    effect: impl FnOnce() -> Result<T, HostError>,
) -> Result<T, HostError> {
    let current = records.durable_epoch()?;
    if requested > current || (!earlier_epoch && requested != current) {
        return Err(HostError::Revoked);
    }
    records
        .with_stable_epoch(current.get(), || {
            match remote.join("private-writer-v1").symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => effect(),
                _ => Err(HostError::Revoked),
            }
        })
        .ok_or(HostError::Revoked)?
}

fn matches_record(peer: &TeamPeer, record: &PersonalUiaRecord) -> bool {
    peer.instance.key == record.instance
        && peer.instance.coordinator.node == record.coordinator_node
        && peer.instance.coordinator.key_fingerprint == record.coordinator_key
        && peer.config_revision == record.config_revision
}

fn check_plan_step(plan: &Plan, selection: &TeamSelection, starting: bool) -> TeamResult<()> {
    let tenant = &selection.issuer.instance.key.scope.tenant;
    let step = plan
        .nodes
        .iter()
        .find(|step| step.id == selection.step)
        .ok_or(TeamError::Denied)?;
    if plan.tenant.as_ref() != Some(tenant)
        || !step.write_scope.is_empty()
        || !matches!(
            step.kind,
            PlanNodeKind::Analysis | PlanNodeKind::Verification
        )
        || matches!(
            step.status,
            PlanNodeStatus::Superseded | PlanNodeStatus::Invalidated
        )
        || (starting
            && (!matches!(
                step.status,
                PlanNodeStatus::Ready | PlanNodeStatus::InProgress
            ) || !step.dependencies.iter().all(|required| {
                plan.nodes.iter().any(|node| {
                    &node.id == required && matches!(node.status, PlanNodeStatus::Completed)
                })
            })))
    {
        return Err(TeamError::Denied);
    }
    Ok(())
}

struct TeamStorage {
    store: TeamContributionStore,
    evidence: File,
    /// The path of the pinned `evidence` directory.
    evidence_path: PathBuf,
}

fn team_storage(target: &Target, create: bool) -> TeamResult<TeamStorage> {
    let identity = target
        .directory_identity()
        .map_err(|_| TeamError::Evidence)?;
    let scope = &target.record().instance.scope;
    owner_storage(target.remote_dir(), identity, scope, create)
}

fn owner_storage(
    remote_dir: &Path,
    identity: (u64, u64),
    scope: &AssistantScope,
    create: bool,
) -> TeamResult<TeamStorage> {
    let (root, path) =
        owner_root(remote_dir, identity, scope, create)?.ok_or(TeamError::Evidence)?;
    let child = |name| team_child(&root, name, create).map_err(|_| TeamError::Evidence);
    let ledger = child("ledger")?;
    let evidence = child("evidence")?;
    let ledger_path = path.join("ledger");
    let evidence_path = path.join("evidence");
    require_pinned(&ledger, &ledger_path)?;
    require_pinned(&evidence, &evidence_path)?;
    let store = if create {
        TeamContributionStore::open(&ledger_path)?
    } else {
        TeamContributionStore::open_existing(&ledger_path)?
    };
    Ok(TeamStorage {
        store,
        evidence,
        evidence_path,
    })
}

/// The private directory of one owner's teams. None if it was never created.
fn owner_root(
    remote_dir: &Path,
    identity: (u64, u64),
    scope: &AssistantScope,
    create: bool,
) -> TeamResult<Option<(File, PathBuf)>> {
    let scope = serde_json::to_vec(&("harw.team.owner/v1", scope))?;
    let owner = ContentDigest::of(&scope).to_string();
    let mut directory = open_private(remote_dir).map_err(|_| TeamError::Evidence)?;
    let meta = directory.metadata().map_err(|_| TeamError::Evidence)?;
    if (meta.dev(), meta.ino()) != identity {
        return Err(TeamError::Denied);
    }
    for name in ["personal-uia-teams", &owner] {
        directory = match team_child(&directory, name, create) {
            Ok(child) => child,
            Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(_) => return Err(TeamError::Evidence),
        };
    }
    let path = remote_dir.join("personal-uia-teams").join(owner);
    Ok(Some((directory, path)))
}

/// The path must still lead to the directory that was opened step by step.
fn require_pinned(directory: &File, path: &Path) -> TeamResult<()> {
    let canonical = open_private(path).map_err(|_| TeamError::Evidence)?;
    let pinned = directory.metadata().map_err(|_| TeamError::Evidence)?;
    let current = canonical.metadata().map_err(|_| TeamError::Evidence)?;
    if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
        return Err(TeamError::Denied);
    }
    Ok(())
}

fn team_child(parent: &File, name: &str, create: bool) -> std::io::Result<File> {
    if create {
        private_child(parent, name)
    } else {
        open_team_directory(parent, name)
    }
}

fn open_team_directory(parent: &File, name: &str) -> std::io::Result<File> {
    let directory = harw_fsutil::open_dir_at(parent.as_fd(), Path::new(name))?;
    ensure_owned_directory(&directory)?;
    if directory.metadata()?.mode() & 0o077 != 0 {
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    Ok(directory)
}

/// Start work, or return what an earlier start already produced. `None` means
/// that new work is paused and this contribution has not started.
fn start<A: TeamAuthority>(
    store: &TeamContributionStore,
    authority: &A,
    open: &dyn Fn() -> bool,
    request: &ContributionRequest,
    operation: impl FnOnce(&NewWork<'_, A>) -> TeamResult<ContributionReceipt>,
) -> TeamResult<Option<Value>> {
    let gated = NewWork {
        authority,
        open,
        held: Cell::new(false),
    };
    let result = operation(&gated);
    if !gated.held.get() {
        return receipt_output(store, request, &result?).map(Some);
    }
    // An admitted receipt is not reported, so the caller starts no worker.
    match store.receipt(authority, request)? {
        Some(receipt) if receipt.status != ContributionStatus::Admitted => {
            receipt_output(store, request, &receipt).map(Some)
        }
        _ => Ok(None),
    }
}

/// `None` only if paused new work kept a contribution from starting.
fn run(
    command: &TeamOperation,
    storage: &TeamStorage,
    authority: &impl TeamAuthority,
    device: &DeviceId,
    open: &dyn Fn() -> bool,
) -> TeamResult<Option<Value>> {
    let store = &storage.store;
    let reader = EvidenceDirectory::new(&storage.evidence)?;
    match command {
        TeamOperation::Grant(grant, expected) => store
            .replace_grant(authority, *expected, grant)
            .map(|()| Some(json!({"revision": grant.revision, "revoked": grant.revoked}))),
        TeamOperation::Publish(grant, from) => store
            .with_granted_artifact_checked(
                authority,
                grant,
                &offered(grant, from)?,
                |artifact, current| {
                    reader
                        .publish(artifact, from, current)
                        .and_then(|read| serde_json::to_value(read).map_err(TeamError::from))
                },
            )
            .map(Some),
        TeamOperation::Contribute(request, limit) => {
            start(store, authority, open, request, |gated| {
                if request.work.is_some() {
                    contribution::admit(gated, storage, request, limit.as_ref())
                } else {
                    store.submit(gated, &storage.evidence_path, request)
                }
            })
        }
        TeamOperation::Run(request) => start(store, authority, open, request, |gated| {
            store.run_admitted(gated, &reader, request)
        }),
        TeamOperation::Cancel(grant, request) => {
            let cancelled = match store.cancel_before_dispatch(authority, grant, request) {
                Err(TeamError::AlreadyStarted | TeamError::Denied) => store.cancel_admitted(
                    authority,
                    grant,
                    request,
                    ApprovalActor::Operator {
                        id: device.as_str().to_owned(),
                    },
                ),
                result => result,
            };
            cancelled
                .and_then(|receipt| receipt_output(store, request, &receipt))
                .map(Some)
        }
        TeamOperation::Receipt(request) => store
            .receipt(authority, request)
            .and_then(|receipt| receipt_output(store, request, &receipt))
            .map(Some),
    }
}

/// The granted artifact that this file is. The publication itself reads the
/// file again and compares it with the grant.
fn offered(grant: &PeerReadGrant, from: &Path) -> TeamResult<ContentDigest> {
    if grant.artifacts().count() == 1 {
        return Ok(grant.artifact.digest);
    }
    let input = open_nofollow(from, OpenMode::read_only()).map_err(|_| TeamError::Evidence)?;
    let digest = ContentDigest::of(&bounded_read(input, MAX_ARTIFACT_BYTES)?);
    grant
        .artifacts()
        .find(|artifact| artifact.digest == digest)
        .map(|artifact| artifact.digest)
        .ok_or(TeamError::Evidence)
}

/// The receipt, with the work ID once a job exists. A missing receipt is null.
/// Analysis and review work adds its result and its measured use, which is
/// null while it is unknown.
fn receipt_output(
    store: &TeamContributionStore,
    request: &ContributionRequest,
    receipt: &impl Serialize,
) -> TeamResult<Value> {
    let mut output = serde_json::to_value(receipt)?;
    if let Some(fields) = output.as_object_mut()
        && let Some(work_id) = store.work_id(request)?
    {
        let owner = &request.issuer.instance.key.scope;
        if request.work.is_some()
            && let Some(row) = contribution::contribution_status(store, owner, &work_id)?
        {
            fields.insert("result".into(), json!(row.output));
            fields.insert("tokens".into(), json!(row.tokens));
            fields.insert("wall_secs".into(), json!(row.wall_secs));
        }
        fields.insert("work_id".into(), json!(work_id));
    }
    Ok(output)
}

struct EvidenceDirectory<'a>(&'a File);

impl<'a> EvidenceDirectory<'a> {
    fn new(directory: &'a File) -> TeamResult<Self> {
        ensure_owned_directory(directory).map_err(|_| TeamError::Evidence)?;
        let metadata = directory.metadata().map_err(|_| TeamError::Evidence)?;
        if metadata.mode() & 0o077 != 0 {
            return Err(TeamError::Evidence);
        }
        Ok(Self(directory))
    }

    /// The published bytes of exactly this artifact.
    fn read(&self, evidence: &ApprovedArtifact) -> TeamResult<Vec<u8>> {
        self.checked(evidence).map(|(bytes, _)| bytes)
    }

    fn checked(&self, evidence: &ApprovedArtifact) -> TeamResult<(Vec<u8>, ArtifactRead)> {
        let name = evidence.digest.to_string();
        let input = open_beneath(self.0.as_fd(), Path::new(&name), OpenMode::read_only())
            .map_err(|_| TeamError::Evidence)?;
        ensure_private_regular(&input).map_err(|_| TeamError::Evidence)?;
        checked_bytes(input, evidence)
    }

    fn publish(
        &self,
        evidence: &ApprovedArtifact,
        from: &Path,
        current: impl Fn() -> bool,
    ) -> TeamResult<ArtifactRead> {
        let input = open_nofollow(from, OpenMode::read_only()).map_err(|_| TeamError::Evidence)?;
        let (bytes, read) = checked_bytes(input, evidence)?;
        if !current() {
            return Err(TeamError::Denied);
        }
        let name = evidence.digest.to_string();
        let outcome = write_atomic_at_checked(
            self.0.as_fd(),
            OsStr::new(&name),
            &bytes,
            AtomicWriteOptions::private(),
            || {
                if current() {
                    Ok(())
                } else {
                    Err(std::io::ErrorKind::PermissionDenied.into())
                }
            },
        )
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::PermissionDenied => TeamError::Denied,
            _ => TeamError::Evidence,
        })?;
        if matches!(outcome, AtomicWriteOutcome::DurabilityUncertain(_)) {
            return Err(TeamError::Evidence);
        }
        Ok(read)
    }
}

impl ApprovedArtifactReader for EvidenceDirectory<'_> {
    fn verify(&self, evidence: &ApprovedArtifact) -> TeamResult<ArtifactRead> {
        self.checked(evidence).map(|(_, read)| read)
    }
}

fn read_spec<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let input = open_nofollow(path, OpenMode::read_only())
        .map_err(|_| "Team specification is unavailable.")?;
    let bytes = bounded_read(input, MAX_SPEC_BYTES).map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes).map_err(|_| "Team specification is invalid.".into())
}

fn bounded_read(mut input: File, max_bytes: u32) -> TeamResult<Vec<u8>> {
    let metadata = input.metadata().map_err(|_| TeamError::Evidence)?;
    if !metadata.is_file() || metadata.len() > u64::from(max_bytes) {
        return Err(TeamError::Evidence);
    }
    let mut buffer = Vec::new();
    (&mut input)
        .take(metadata.len())
        .read_to_end(&mut buffer)
        .map_err(|_| TeamError::Evidence)?;
    let final_size = input.metadata().map_err(|_| TeamError::Evidence)?.len();
    if buffer.len() as u64 != metadata.len() || final_size != metadata.len() {
        return Err(TeamError::Evidence);
    }
    Ok(buffer)
}

fn checked_bytes(input: File, evidence: &ApprovedArtifact) -> TeamResult<(Vec<u8>, ArtifactRead)> {
    let ceiling = evidence.max_bytes.get();
    if ceiling > MAX_ARTIFACT_BYTES {
        return Err(TeamError::Evidence);
    }
    let bytes = bounded_read(input, ceiling)?;
    let digest = ContentDigest::of(&bytes);
    if digest != evidence.digest {
        return Err(TeamError::Evidence);
    }
    let read = ArtifactRead {
        digest,
        bytes: u32::try_from(bytes.len()).map_err(|_| TeamError::Evidence)?,
    };
    Ok((bytes, read))
}

#[cfg(test)]
mod tests {
    use std::{fs, num::NonZeroU32, os::unix::fs::PermissionsExt as _};

    use harw_fsutil::open_dir_nofollow;
    use harw_plan_bridge::team_contribution::{ContributionSpec, ReturnSchema, WorkTerms};
    use harw_protocol::uia::{
        AssistantContributionKind, AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef,
        CoordinatorRef,
    };
    use harw_types::{NodeId, TenantId};
    use jiff::{SignedDuration, Timestamp};

    use super::*;

    struct CurrentOwner;

    impl TeamAuthority for CurrentOwner {
        fn with_current_owner<T>(
            &self,
            _: &PeerReadGrant,
            operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
        ) -> TeamResult<T> {
            operation(&SystemClock)
        }

        fn with_current_peer<T>(
            &self,
            _: &ContributionRequest,
            operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
        ) -> TeamResult<T> {
            operation(&SystemClock)
        }
    }

    fn team_peer(name: &str) -> Result<TeamPeer, Box<dyn std::error::Error>> {
        Ok(TeamPeer {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: NodeId::try_from_str("owner-authority")?,
                        issuer_key_fingerprint: [1; 32],
                        tenant: TenantId::try_from_str("tenant")?,
                        user_id: "operator".into(),
                    },
                    instance_id: AssistantInstanceId::parse(name)?,
                },
                coordinator: CoordinatorRef {
                    node: NodeId::try_from_str("coordinator")?,
                    key_fingerprint: [2; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            config_revision: NonZeroU64::MIN,
        })
    }

    /// One occurrence reserves 32 of the team's 64 bytes.
    fn occurrence(
        number: u64,
        bytes: &[u8],
        expires_at: Timestamp,
    ) -> Result<(PeerReadGrant, ContributionRequest), Box<dyn std::error::Error>> {
        let grant = PeerReadGrant {
            team_id: "review".into(),
            project: "release-project".into(),
            plan_id: PlanId::parse("release")?,
            plan_revision: RevisionId::new(4),
            step: TaskId::new("verify-evidence"),
            contribution_revision: NonZeroU64::MIN,
            occurrence: NonZeroU64::new(number).ok_or("occurrence")?,
            issuer: team_peer("first-assistant")?,
            recipient: team_peer("second-assistant")?,
            artifact: ApprovedArtifact {
                digest: ContentDigest::of(bytes),
                max_bytes: NonZeroU32::new(32).ok_or("test limit")?,
            },
            revision: NonZeroU64::MIN,
            expires_at,
            team_bytes: NonZeroU64::new(64).ok_or("test budget")?,
            revoked: false,
            work: None,
        };
        let request = ContributionRequest {
            team_id: grant.team_id.clone(),
            project: grant.project.clone(),
            plan_id: grant.plan_id.clone(),
            plan_revision: grant.plan_revision,
            step: grant.step.clone(),
            contribution_revision: grant.contribution_revision,
            occurrence: grant.occurrence,
            issuer: grant.issuer.clone(),
            recipient: grant.recipient.clone(),
            grant_revision: grant.revision,
            artifact: grant.artifact,
            work: None,
        };
        Ok((grant, request))
    }

    #[test]
    fn paused_new_work_starts_no_contribution_but_keeps_receipts_and_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("selected-evidence");
        let bytes = b"reviewed release evidence";
        fs::write(&source, bytes)?;
        let evidence_path = temp.path().join("evidence");
        fs::create_dir(&evidence_path)?;
        fs::set_permissions(&evidence_path, fs::Permissions::from_mode(0o700))?;
        let storage = TeamStorage {
            store: TeamContributionStore::open(&temp.path().join("ledger"))?,
            evidence: File::from(open_dir_nofollow(&evidence_path)?),
            evidence_path,
        };
        let device = DeviceId::try_from_str("owner-device")?;
        let open = Cell::new(false);
        let perform = |operation: &TeamOperation| {
            run(operation, &storage, &CurrentOwner, &device, &|| open.get())
        };
        let state = |operation: &TeamOperation| {
            perform(operation)
                .map(|output| output.map(|receipt| receipt["status"]["state"].clone()))
        };
        let expires_at = Timestamp::now().checked_add(SignedDuration::from_secs(600))?;
        let (grant, request) = occurrence(1, bytes, expires_at)?;
        let contribute = TeamOperation::Contribute(request.clone(), None);
        let work = TeamOperation::Run(request.clone());
        let receipt = TeamOperation::Receipt(request.clone());

        // Paused from the start: grants and publication stay available.
        assert!(perform(&TeamOperation::Grant(grant.clone(), None))?.is_some());
        assert!(perform(&TeamOperation::Publish(grant, source))?.is_some());
        assert_eq!(perform(&contribute)?, None);
        assert!(storage.store.work_id(&request)?.is_none());
        assert_eq!(perform(&receipt)?, Some(Value::Null));

        open.set(true);
        let admitted = perform(&contribute)?.ok_or("admitted contribution")?;
        assert_eq!(admitted["status"]["state"], "admitted");
        assert!(!admitted["work_id"].is_null());

        // An admitted job waits. It is neither read nor reported as started.
        open.set(false);
        assert_eq!(perform(&work)?, None);
        assert_eq!(perform(&contribute)?, None);
        assert_eq!(state(&receipt)?, Some(json!("admitted")));

        open.set(true);
        assert_eq!(state(&work)?, Some(json!("verified")));
        open.set(false);
        assert_eq!(state(&contribute)?, Some(json!("verified")));
        assert_eq!(state(&work)?, Some(json!("verified")));

        let (grant, request) = occurrence(2, bytes, expires_at)?;
        assert!(perform(&TeamOperation::Grant(grant.clone(), None))?.is_some());
        open.set(true);
        assert_eq!(
            state(&TeamOperation::Contribute(request.clone(), None))?,
            Some(json!("admitted"))
        );
        open.set(false);
        let stopped = perform(&TeamOperation::Cancel(Box::new(grant), request))?
            .ok_or("cancelled contribution")?;
        assert_eq!(
            stopped["status"],
            json!({"state": "cancelled", "started": false})
        );
        Ok(())
    }

    /// A review of two artifacts within 5000 tokens.
    fn review(
        first: &[u8],
        second: &[u8],
    ) -> Result<(PeerReadGrant, ContributionRequest), Box<dyn std::error::Error>> {
        let expires_at = Timestamp::now().checked_add(SignedDuration::from_secs(600))?;
        let (mut grant, _) = occurrence(1, first, expires_at)?;
        let terms = WorkTerms {
            kind: AssistantContributionKind::Review,
            artifacts: vec![ApprovedArtifact {
                digest: ContentDigest::of(second),
                max_bytes: NonZeroU32::new(32).ok_or("test limit")?,
            }],
            max_tokens: NonZeroU64::new(5000).ok_or("test tokens")?,
            wall_secs: NonZeroU32::new(60).ok_or("test wall")?,
        };
        let spec = ContributionSpec {
            request_id: "request-1".into(),
            kind: terms.kind,
            return_schema: ReturnSchema::FindingsV1,
            brief: "Compare both notes.".into(),
            criteria: vec!["Dates agree".into()],
            dependencies: Vec::new(),
            artifacts: terms.artifacts.clone(),
            max_tokens: terms.max_tokens,
            wall_secs: terms.wall_secs,
            deadline: expires_at,
        };
        grant.work = Some(terms);
        let request = ContributionRequest::for_grant(&grant, Some(Box::new(spec)));
        Ok((grant, request))
    }

    #[test]
    fn a_review_needs_every_artifact_and_open_work_and_is_never_run_as_a_check()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let evidence_path = temp.path().join("evidence");
        fs::create_dir(&evidence_path)?;
        fs::set_permissions(&evidence_path, fs::Permissions::from_mode(0o700))?;
        let storage = TeamStorage {
            store: TeamContributionStore::open(&temp.path().join("ledger"))?,
            evidence: File::from(open_dir_nofollow(&evidence_path)?),
            evidence_path,
        };
        let device = DeviceId::try_from_str("owner-device")?;
        let open = Cell::new(true);
        let perform = |operation: &TeamOperation| {
            run(operation, &storage, &CurrentOwner, &device, &|| open.get())
        };
        let (grant, request) = review(b"first note", b"second note")?;
        assert!(perform(&TeamOperation::Grant(grant.clone(), None))?.is_some());
        let contribute = TeamOperation::Contribute(request.clone(), None);
        for note in ["first note", "second note"] {
            // Nothing is reserved while an artifact is missing.
            assert!(matches!(perform(&contribute), Err(TeamError::Evidence)));
            assert!(storage.store.work_id(&request)?.is_none());
            let source = temp.path().join("note");
            fs::write(&source, note)?;
            let published =
                perform(&TeamOperation::Publish(grant.clone(), source))?.ok_or("published note")?;
            assert_eq!(
                published["digest"],
                json!(ContentDigest::of(note.as_bytes()))
            );
        }
        let source = temp.path().join("note");
        fs::write(&source, "another note")?;
        assert!(perform(&TeamOperation::Publish(grant, source)).is_err());

        open.set(false);
        assert_eq!(perform(&contribute)?, None);
        assert!(storage.store.work_id(&request)?.is_none());
        open.set(true);
        let admitted = perform(&contribute)?.ok_or("admitted review")?;
        assert_eq!(admitted["status"]["state"], "admitted");
        assert_eq!(
            (&admitted["result"], &admitted["tokens"]),
            (&Value::Null, &json!(0))
        );
        assert!(matches!(
            perform(&TeamOperation::Run(request)),
            Err(TeamError::Denied)
        ));
        Ok(())
    }

    #[test]
    fn team_cancel_json_probe_requires_both_owner_grant_and_exact_request()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::cli::{Cli, Command, UiaAction};
        use clap::Parser as _;

        let base = [
            "harw",
            "--json",
            "uia",
            "team",
            "--device",
            "owner-device",
            "cancel",
        ];
        for incomplete in [["--grant", "grant.json"], ["--spec", "request.json"]] {
            assert!(Cli::try_parse_from(base.into_iter().chain(incomplete)).is_err());
        }
        let cli = Cli::try_parse_from(base.into_iter().chain([
            "--grant",
            "grant.json",
            "--spec",
            "request.json",
        ]))?;
        assert!(cli.global.json);
        let Some(Command::Uia {
            action: UiaAction::Team(args),
        }) = cli.command
        else {
            return Err("wrong command".into());
        };
        assert_eq!(args.device, "owner-device");
        let TeamCommand::Cancel { grant, spec } = args.command else {
            return Err("wrong team action".into());
        };
        assert_eq!(grant, Path::new("grant.json"));
        assert_eq!(spec, Path::new("request.json"));
        Ok(())
    }

    #[test]
    fn the_team_worker_repeats_only_the_selected_contribution()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::cli::{Cli, Command as CliCommand, UiaAction};
        use clap::Parser as _;

        let device = DeviceId::try_from_str("owner-device")?;
        let command = worker_command(
            Path::new("/owner-home"),
            "owner",
            &device,
            Path::new("request.json"),
        )?;
        assert_eq!(command.get_current_dir(), None);
        let arguments: Vec<_> = command.get_args().collect();
        assert_eq!(
            arguments,
            [
                "--home",
                "/owner-home",
                "--profile",
                "owner",
                "uia",
                "team",
                "--device",
                "owner-device",
                "run",
                "--spec",
                "request.json",
            ]
        );
        let cli = Cli::try_parse_from(std::iter::once(OsStr::new("harw")).chain(arguments))?;
        assert_eq!(cli.global.home.as_deref(), Some(Path::new("/owner-home")));
        assert_eq!(cli.global.profile.as_deref(), Some("owner"));
        let Some(CliCommand::Uia {
            action: UiaAction::Team(args),
        }) = cli.command
        else {
            return Err("wrong command".into());
        };
        assert_eq!(args.device, device.as_str());
        let TeamCommand::Run { spec } = args.command else {
            return Err("wrong team action".into());
        };
        assert_eq!(spec, Path::new("request.json"));
        Ok(())
    }

    #[test]
    fn stored_work_is_selected_by_its_handle_only() -> Result<(), Box<dyn std::error::Error>> {
        use crate::cli::{Cli, Command as CliCommand, UiaAction};
        use clap::Parser as _;

        let (_, request) = review(b"first note", b"second note")?;
        let device = DeviceId::try_from_str("owner-device")?;
        let command = contribution::worker_command(
            &contribution::Launch {
                home: Path::new("/owner-home"),
                remote_dir: Path::new("/owner-home/remote"),
                profile: "owner",
                device: &device,
                project_root: Path::new("/project"),
            },
            &request,
        )?;
        assert_eq!(command.get_current_dir(), Some(Path::new("/project")));
        let arguments: Vec<_> = command.get_args().collect();
        // Neither the recipient nor any text of the request is visible.
        for argument in &arguments {
            let argument = argument.to_string_lossy();
            assert!(!argument.contains("second-assistant") && !argument.contains("Compare"));
        }
        let cli = Cli::try_parse_from(std::iter::once(OsStr::new("harw")).chain(arguments))?;
        let Some(CliCommand::Uia {
            action: UiaAction::Team(args),
        }) = cli.command
        else {
            return Err("wrong command".into());
        };
        let TeamCommand::Work {
            instance,
            team,
            contribution,
        } = args.command
        else {
            return Err("wrong team action".into());
        };
        assert_eq!(
            (instance.as_str(), team.as_str()),
            ("first-assistant", "review")
        );
        assert_eq!(contribution, request.handle()?.to_string());
        assert!(
            TeamOperation::from_args(TeamCommand::Work {
                instance,
                team,
                contribution,
            })
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn only_contention_is_retried_and_only_within_the_bound()
    -> Result<(), Box<dyn std::error::Error>> {
        let calls = std::cell::Cell::new(0_u32);
        let attempt = |fails: u32, error: fn() -> TeamError| {
            calls.set(calls.get() + 1);
            if calls.get() <= fails {
                Err(error())
            } else {
                Ok(())
            }
        };
        let held = || TeamError::Storage(StoreError::Contended { id: "held".into() });
        with_retry(2, || attempt(1, held))?;
        assert_eq!(calls.replace(0), 2);
        assert!(matches!(
            with_retry(2, || attempt(9, || TeamError::Denied)),
            Err(TeamError::Denied)
        ));
        assert_eq!(calls.replace(0), 2);
        assert!(matches!(
            with_retry(2, || attempt(9, || TeamError::Conflict)),
            Err(TeamError::Conflict)
        ));
        assert_eq!(calls.get(), 1);
        Ok(())
    }

    #[test]
    fn only_observation_and_settlement_accept_the_original_epoch_after_a_local_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let records = RecordStore::new(&root.path().join("host"));
        let original = NonZeroU64::new(records.next_epoch()?).ok_or("original epoch")?;
        with_team_epoch(root.path(), &records, original, false, || Ok(()))?;
        let current = NonZeroU64::new(records.next_epoch()?).ok_or("current epoch")?;
        assert!(with_team_epoch(root.path(), &records, original, false, || Ok(())).is_err());
        with_team_epoch(root.path(), &records, original, true, || Ok(()))?;
        let future = current.checked_add(1).ok_or("future epoch")?;
        assert!(with_team_epoch(root.path(), &records, future, true, || Ok(())).is_err());
        fs::create_dir(root.path().join("private-writer-v1"))?;
        assert!(with_team_epoch(root.path(), &records, current, true, || Ok(())).is_err());
        Ok(())
    }

    #[test]
    fn shares_and_verifies_only_an_approved_digest_under_the_pinned_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("selected-evidence");
        let evidence_root = temp.path().join("shared-evidence");
        fs::create_dir(&evidence_root)?;
        fs::set_permissions(&evidence_root, fs::Permissions::from_mode(0o700))?;
        let trusted = File::from(open_dir_nofollow(&evidence_root)?);
        let directory = EvidenceDirectory::new(&trusted)?;
        let bytes = b"reviewed release evidence";
        fs::write(&source, bytes)?;
        let evidence = ApprovedArtifact {
            digest: ContentDigest::of(bytes),
            max_bytes: NonZeroU32::new(32).ok_or("test limit")?,
        };
        assert!(directory.verify(&evidence).is_err());
        // The source is valid when read. Expire during the temporary write.
        let checked = std::cell::Cell::new(false);
        assert!(matches!(
            directory.publish(&evidence, &source, || !checked.replace(true)),
            Err(TeamError::Denied)
        ));
        assert_eq!(fs::read_dir(&evidence_root)?.count(), 0);
        let published = directory.publish(&evidence, &source, || true)?;
        assert_eq!(published.digest, evidence.digest);
        assert_eq!(published.bytes, u32::try_from(bytes.len())?);
        let seen = directory.verify(&evidence)?;
        assert_eq!(seen.digest, evidence.digest);
        assert_eq!(seen.bytes, published.bytes);

        fs::write(&source, b"different bytes")?;
        assert!(directory.publish(&evidence, &source, || true).is_err());
        let published_path = evidence_root.join(evidence.digest.to_string());
        assert_eq!(fs::read(&published_path)?.as_slice(), bytes.as_slice());
        fs::remove_file(&published_path)?;
        std::os::unix::fs::symlink(&source, &published_path)?;
        assert!(directory.verify(&evidence).is_err());
        Ok(())
    }
}
