//! Explicit owner team actions, bounded local evidence verification and
//! analysis or review work of one assistant for another.

use std::{
    cell::Cell,
    ffi::OsStr,
    fs::File,
    io::Read,
    num::{NonZeroU32, NonZeroU64},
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
    FilePlanStore, Plan, PlanAction, PlanError, PlanId, PlanNode, PlanNodeKind, PlanNodeStatus,
    PlanResult, PlanStore as _, PlanToolConfig, RevisionId, TaskId,
};
use harw_plan_bridge::team_contribution::{
    ASKING_PLAN, ASKING_STEP, ApprovedArtifact, ApprovedArtifactReader, ArtifactRead,
    ContributionReceipt, ContributionRequest, ContributionSpec, ContributionStatus, INCIDENT_PLAN,
    INCIDENT_STEP, INCIDENT_TEAM, IncidentEvidence, MAX_ARTIFACT_BYTES, MAX_INCIDENT_REVIEWS,
    MAX_TEAM_BYTES, PeerReadGrant, ReturnSchema, TeamAuthority, TeamContributionRow,
    TeamContributionStore, TeamError, TeamHandle, TeamLedgerView, TeamLimit, TeamPeer, TeamResult,
    WorkTerms, asking, asking_owner, incident_owner, incident_project, incident_review,
};
use harw_protocol::uia::{
    AssistantContributionKind, AssistantCooperationGrant, AssistantInstanceRef, AssistantScope,
    CoordinatorRef,
};
use harw_session_host::{HostError, record::RecordStore, uia_catalog::PersonalUiaRecord};
use harw_types::{ApprovalActor, Clock, ContentDigest, DeviceId, SystemClock, TenantId};
use jiff::Timestamp;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_defense::reviewer::{self, ReviewUse},
    personal_uia_grant::Target,
    personal_uia_provision::{open_private, private_child},
};
use requests::AskUse;

const MAX_SPEC_BYTES: u32 = 24 * 1024;
const WORK_PAUSED: &str = "New work is paused for one of the selected assistants, or its state is unreadable. Nothing was started.";
/// Pause between attempts while another process holds the owner's locks.
const RETRY_PAUSE: Duration = Duration::from_millis(250);
/// The plan store for incident reviews, beside the ledger of the owner.
const INCIDENT_PLANS: &str = "incidents";
/// The one for requests under a standing permission, see `requests`.
const ASKING_PLANS: &str = "requests";
/// The one for work that the owner granted without a step of a shared plan.
const WORK_PLANS: &str = "work";
/// Begin the reserved names of such ledgers and of their project.
const WORK_TEAM: &str = "harw-work-";
const WORK_PROJECT: &str = "uia-work-";

/// A private plan of one owner with a single fixed step. It belongs to no
/// project.
struct PrivatePlan {
    directory: &'static str,
    plan: &'static str,
    step: &'static str,
    kind: PlanNodeKind,
    goal: &'static str,
    objective: &'static str,
    missing: &'static str,
}

const REVIEWING: PrivatePlan = PrivatePlan {
    directory: INCIDENT_PLANS,
    plan: INCIDENT_PLAN,
    step: INCIDENT_STEP,
    kind: PlanNodeKind::Verification,
    goal: "Zweitprüfung von Vorfällen",
    objective: "Freigegebene Belege eines Vorfalls unabhängig prüfen",
    missing: "There is no plan for incident reviews.",
};

/// The step never changes, because a higher revision would clear the grants of
/// every ledger that names it.
const ASKING: PrivatePlan = PrivatePlan {
    directory: ASKING_PLANS,
    plan: ASKING_PLAN,
    step: ASKING_STEP,
    kind: PlanNodeKind::Analysis,
    goal: "Requests between assistants under a standing permission",
    objective: "Answer one request from its brief alone",
    missing: "There is no plan for requests between assistants.",
};

/// This step never changes either, for the same reason.
const WORKING: PrivatePlan = PrivatePlan {
    directory: WORK_PLANS,
    plan: AssistantCooperationGrant::FREE_PLAN,
    step: "work",
    kind: PlanNodeKind::Analysis,
    goal: "Work between assistants that the owner granted once",
    objective: "Answer one granted request from its brief and its artifacts",
    missing: "There is no plan for work without a plan step.",
};

/// The reserved ledger for the work of one group without a plan step. A ledger
/// never drops an entry, so a full one is followed by the next in the series.
fn work_team(group: ContentDigest, series: u32) -> String {
    format!("{WORK_TEAM}{group}-{series}")
}

/// The group and series in a name of [`work_team`]. None for every other name.
fn work_group(team_id: &str) -> Option<(ContentDigest, u32)> {
    let (group, series) = team_id.strip_prefix(WORK_TEAM)?.split_once('-')?;
    let found: (ContentDigest, u32) = (group.parse().ok()?, series.parse().ok()?);
    (work_team(found.0, found.1) == team_id).then_some(found)
}

/// The reserved project label for such work of one owner's assistants.
fn work_project(owner: ContentDigest) -> String {
    format!("{WORK_PROJECT}{owner}")
}

/// The owner in a label of [`work_project`]. None for every other label.
fn work_owner(project: &str) -> Option<ContentDigest> {
    let text = project.strip_prefix(WORK_PROJECT)?;
    let owner: ContentDigest = text.parse().ok()?;
    (owner.to_string() == text).then_some(owner)
}

/// Whether this is work without a plan step. The reserved team and the
/// reserved project are only valid together.
fn work_pair(team_id: &str, project: &str) -> TeamResult<bool> {
    match (work_group(team_id).is_some(), work_owner(project).is_some()) {
        (true, true) => Ok(true),
        (false, false) => Ok(false),
        _ => Err(TeamError::Denied),
    }
}

pub(crate) mod compare;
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
    /// Let one assistant ask another by itself.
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
            contribution::execute(&home, &profile, &device, &selected)?;
            // The result stays in the ledger. Showing the review stores it later.
            if team == INCIDENT_TEAM
                && reviewer::settle(&home, &device, &instance, selected.contribution).is_err()
            {
                tracing::warn!("incident review result was not stored");
            }
            return Ok(());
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
        asking: false,
        admitted: false,
    };
    let creates_ledger = matches!(&operation, TeamOperation::Grant(..));
    // An admitted contribution can still be stopped after a coordinator
    // restart. Each effect checks its own epoch again.
    let epoch = if authority.receipt_only || matches!(&operation, TeamOperation::Cancel(..)) {
        EpochRule::Earlier
    } else {
        EpochRule::Current
    };
    // Only called while the authority holds the catalog lock on both records.
    let open = || issuer.require_new_work().is_ok() && recipient.require_new_work().is_ok();
    let mut output = with_retry(operation.attempts(), || {
        let storage =
            authority.with_epoch(false, epoch, || team_storage(&issuer, creates_ledger))?;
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
    // Neither the review of an incident nor a request under a standing
    // permission nor work without a plan step belongs to a project directory.
    if let Some(owner) = incident_owner(required_project) {
        return open_private_plan(home, profile, owner, &REVIEWING);
    }
    if let Some(owner) = asking_owner(required_project) {
        return open_private_plan(home, profile, owner, &ASKING);
    }
    if let Some(owner) = work_owner(required_project) {
        return open_private_plan(home, profile, owner, &WORKING);
    }
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    open_plan_at(home, profile, &cwd, required_project)
}

/// The private plan of this owner. It is never created here.
fn open_private_plan(
    home: &Path,
    profile: &str,
    owner: ContentDigest,
    fixed: &PrivatePlan,
) -> Result<FilePlanStore, String> {
    let path = harw_home::profile_dir(home, profile)
        .map_err(|error| error.to_string())?
        .join(crate::session_serve::STATE_DIR_NAME)
        .join("remote")
        .join("personal-uia-teams")
        .join(owner.to_string())
        .join(fixed.directory);
    open_private(&path).map_err(|_| fixed.missing)?;
    FilePlanStore::open_existing(&path, PlanToolConfig::enabled_defaults())
        .map_err(|error| error.to_string())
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

/// Where [`open_plan_at`] finds the plans. It opens and locks nothing. A
/// project with its own memory has no team plans.
fn plan_location(
    home: &Path,
    profile: &str,
    root: &Path,
    required_project: &str,
) -> Result<(PathBuf, PlanToolConfig), String> {
    // The reason can name the folder, so it is never passed on.
    crate::runtime_entry::refuse_isolated(home, root, "Team plans").map_err(|_| {
        "Team plans are unavailable in a project whose memory is separate or cannot be verified."
    })?;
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
    /// Whether this may use the names reserved for a standing permission.
    asking: bool,
    /// Whether this only acts for work which the ledger already has. New work
    /// stays bound to the current epoch.
    admitted: bool,
}

/// Which epoch of the coordinator the selected peers may name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EpochRule {
    Current,
    /// Also an earlier one, for what starts and shows nothing new.
    Earlier,
    /// Also an earlier one that both assistants still cover. A restart keeps
    /// accepted work, a restore or a handover ends it.
    Accepted,
}

impl LocalOwner<'_> {
    fn with_current<T>(
        &self,
        starting: bool,
        operation: impl FnOnce() -> TeamResult<T>,
    ) -> TeamResult<T> {
        let epoch = if self.receipt_only {
            EpochRule::Earlier
        } else {
            EpochRule::Current
        };
        self.with_epoch(starting, epoch, operation)
    }

    fn with_epoch<T>(
        &self,
        starting: bool,
        rule: EpochRule,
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
                let epoch = selection.issuer.instance.coordinator.epoch;
                if rule == EpochRule::Accepted && !still_covered(epoch, [issuer, recipient]) {
                    return Err(HostError::Revoked);
                }
                with_team_epoch(
                    self.issuer.remote_dir(),
                    &self.records,
                    epoch,
                    rule != EpochRule::Current,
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

    /// Reserved work also needs the live approval of the incident's owner. Only
    /// called under every lock of [`Self::with_epoch`]. A pure receipt and a
    /// settlement start and show nothing new, so they stay possible.
    fn require_review(&self, project: &str, usage: Option<ReviewUse<'_>>) -> TeamResult<()> {
        let Some(usage) = usage.filter(|_| !self.receipt_only) else {
            return Ok(());
        };
        if incident_owner(project) != Some(owner_digest(&usage.issuer.scope)?)
            || !reviewer::approved(self.issuer, &usage)
        {
            return Err(TeamError::Denied);
        }
        Ok(())
    }

    /// The same for the reserved names of a standing permission. It needs the
    /// permission itself, as it is stored now.
    fn require_asking(&self, project: &str, usage: Option<AskUse<'_>>) -> TeamResult<()> {
        let Some(usage) = usage.filter(|_| !self.receipt_only) else {
            return Ok(());
        };
        let scope = &self.selection.issuer.instance.key.scope;
        if !self.asking
            || asking_owner(project) != Some(owner_digest(scope)?)
            || !requests::stands(self.issuer, self.recipient, &usage)
        {
            return Err(TeamError::Denied);
        }
        Ok(())
    }

    /// Work without a plan step needs the reserved project of this very owner.
    fn require_work(&self, reserved: bool, project: &str) -> TeamResult<()> {
        let scope = &self.selection.issuer.instance.key.scope;
        if reserved && work_owner(project) != Some(owner_digest(scope)?) {
            return Err(TeamError::Denied);
        }
        Ok(())
    }
}

/// Whether neither assistant was restored or handed over after this epoch.
fn still_covered(epoch: NonZeroU64, records: [&PersonalUiaRecord; 2]) -> bool {
    records
        .iter()
        .all(|record| record.lifecycle.visible_at(epoch))
}

/// What the grant would use of a standing permission. None for other work.
fn granted_asking(grant: &PeerReadGrant) -> TeamResult<Option<AskUse<'_>>> {
    if !asking(&grant.team_id, &grant.project)? {
        return Ok(None);
    }
    let terms = grant
        .work
        .as_ref()
        .filter(|terms| terms.artifacts.is_empty() && requests::is_statement(&grant.artifact))
        .ok_or(TeamError::Denied)?;
    Ok(Some(AskUse {
        team: &grant.team_id,
        request: None,
        kind: terms.kind,
        max_tokens: terms.max_tokens,
    }))
}

/// The same for a request, which also has to name its permission.
fn requested_asking(request: &ContributionRequest) -> TeamResult<Option<AskUse<'_>>> {
    if !asking(&request.team_id, &request.project)? {
        return Ok(None);
    }
    let spec = request
        .work
        .as_deref()
        .filter(|spec| {
            spec.artifacts.is_empty()
                && spec.dependencies.is_empty()
                && requests::is_statement(&request.artifact)
        })
        .ok_or(TeamError::Denied)?;
    Ok(Some(AskUse {
        team: &request.team_id,
        request: Some(&spec.request_id),
        kind: spec.kind,
        max_tokens: spec.max_tokens,
    }))
}

/// What the grant would use of an incident approval. None for ordinary work.
fn granted_review(grant: &PeerReadGrant) -> TeamResult<Option<ReviewUse<'_>>> {
    if !incident_review(&grant.team_id, &grant.project)? {
        return Ok(None);
    }
    let terms = grant
        .work
        .as_ref()
        .filter(|terms| {
            terms.kind == AssistantContributionKind::Review && terms.artifacts.is_empty()
        })
        .ok_or(TeamError::Denied)?;
    Ok(Some(ReviewUse {
        occurrence: grant.occurrence,
        issuer: &grant.issuer.instance.key,
        recipient: &grant.recipient.instance.key,
        artifact: grant.artifact.digest,
        max_tokens: terms.max_tokens,
        wall_secs: terms.wall_secs,
        deadline: grant.expires_at,
    }))
}

/// The same for a request.
fn requested_review(request: &ContributionRequest) -> TeamResult<Option<ReviewUse<'_>>> {
    if !incident_review(&request.team_id, &request.project)? {
        return Ok(None);
    }
    let spec = request
        .work
        .as_deref()
        .filter(|spec| {
            spec.kind == AssistantContributionKind::Review
                && spec.artifacts.is_empty()
                && spec.dependencies.is_empty()
        })
        .ok_or(TeamError::Denied)?;
    Ok(Some(ReviewUse {
        occurrence: request.occurrence,
        issuer: &request.issuer.instance.key,
        recipient: &request.recipient.instance.key,
        artifact: request.artifact.digest,
        max_tokens: spec.max_tokens,
        wall_secs: spec.wall_secs,
        deadline: spec.deadline,
    }))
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
        // Only an owner device creates these grants, after its exact review.
        if work_pair(&grant.team_id, &grant.project)? {
            return Err(TeamError::Denied);
        }
        let review = granted_review(grant)?;
        let asked = granted_asking(grant)?;
        self.with_current(false, || {
            self.require_review(&grant.project, review)?;
            self.require_asking(&grant.project, asked)?;
            operation(&SystemClock)
        })
    }

    fn with_current_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if self.selection != TeamSelection::from(request) {
            return Err(TeamError::Denied);
        }
        let reserved = work_pair(&request.team_id, &request.project)?;
        let review = requested_review(request)?;
        let asked = requested_asking(request)?;
        // This is the authenticated local owner acting for the selected pair.
        let operation = || {
            self.require_work(reserved, &request.project)?;
            self.require_review(&request.project, review)?;
            self.require_asking(&request.project, asked)?;
            operation(&SystemClock)
        };
        if self.admitted {
            self.with_epoch(self.starting, EpochRule::Accepted, operation)
        } else {
            self.with_current(self.starting, operation)
        }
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
        self.with_epoch(false, EpochRule::Earlier, || operation(&SystemClock))
    }

    fn with_running_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        if self.selection != TeamSelection::from(request) {
            return Err(TeamError::Denied);
        }
        let reserved = work_pair(&request.team_id, &request.project)?;
        let review = requested_review(request)?;
        let asked = requested_asking(request)?;
        // The lease proves the attempt. A restarted gateway or a plan step
        // that moved on meanwhile does not void it, a changed plan does.
        let epoch = if request.team_id == INCIDENT_TEAM {
            EpochRule::Earlier
        } else {
            EpochRule::Accepted
        };
        self.with_epoch(false, epoch, || {
            self.require_work(reserved, &request.project)?;
            self.require_review(&request.project, review)?;
            self.require_asking(&request.project, asked)?;
            operation(&SystemClock)
        })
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

fn owner_digest(scope: &AssistantScope) -> TeamResult<ContentDigest> {
    let scope = serde_json::to_vec(&("harw.team.owner/v1", scope))?;
    Ok(ContentDigest::of(&scope))
}

/// The private directory of one owner's teams. None if it was never created.
fn owner_root(
    remote_dir: &Path,
    identity: (u64, u64),
    scope: &AssistantScope,
    create: bool,
) -> TeamResult<Option<(File, PathBuf)>> {
    let owner = owner_digest(scope)?.to_string();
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

/// The ledgers of this owner without creating anything. None if there are none.
fn existing_ledger(target: &Target) -> TeamResult<Option<TeamContributionStore>> {
    let identity = target
        .directory_identity()
        .map_err(|_| TeamError::Evidence)?;
    let scope = &target.record().instance.scope;
    let Some((root, path)) = owner_root(target.remote_dir(), identity, scope, false)? else {
        return Ok(None);
    };
    let directory = match open_team_directory(&root, "ledger") {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(TeamError::Evidence),
    };
    let path = path.join("ledger");
    require_pinned(&directory, &path)?;
    TeamContributionStore::open_existing(&path).map(Some)
}

fn incident_view(
    store: &TeamContributionStore,
    scope: &AssistantScope,
) -> TeamResult<Option<TeamLedgerView>> {
    Ok(store
        .ledgers(scope, Timestamp::now())?
        .into_iter()
        .find(|view| view.team_id == INCIDENT_TEAM))
}

/// All second opinions on incidents of this owner, with the state of their
/// jobs. This creates and starts nothing.
pub(crate) fn incident_reviews(target: &Target) -> TeamResult<Vec<TeamContributionRow>> {
    let Some(store) = existing_ledger(target)? else {
        return Ok(Vec::new());
    };
    let view = incident_view(&store, &target.record().instance.scope)?;
    Ok(view.map(|view| view.contributions).unwrap_or_default())
}

/// One above every number of a grant or a contribution. A gap is not filled,
/// because a grant above it may never have got its contribution.
pub(crate) fn next_incident_occurrence(target: &Target) -> TeamResult<NonZeroU64> {
    let view = existing_ledger(target)?
        .map(|store| incident_view(&store, &target.record().instance.scope))
        .transpose()?
        .flatten();
    free_occurrence(view.as_ref())
}

fn free_occurrence(view: Option<&TeamLedgerView>) -> TeamResult<NonZeroU64> {
    let Some(view) = view else {
        return Ok(NonZeroU64::MIN);
    };
    if view.grants.len().max(view.contributions.len()) >= MAX_INCIDENT_REVIEWS {
        return Err(TeamError::Budget);
    }
    let granted = view.grants.iter().map(|row| row.grant.occurrence);
    let worked = view
        .contributions
        .iter()
        .map(|row| row.receipt.request.occurrence);
    match granted.chain(worked).max() {
        None => Ok(NonZeroU64::MIN),
        Some(highest) => highest.checked_add(1).ok_or(TeamError::Budget),
    }
}

/// One second opinion which the owner has approved in the state of the
/// assignment. Both assistants belong to the same profile.
pub(crate) struct IncidentTask<'a> {
    pub(crate) home: &'a Path,
    pub(crate) profile: &'a str,
    pub(crate) device: &'a DeviceId,
    pub(crate) issuer: &'a Target,
    pub(crate) reviewer: &'a Target,
    pub(crate) epoch: NonZeroU64,
    pub(crate) occurrence: NonZeroU64,
    pub(crate) evidence: &'a IncidentEvidence,
    pub(crate) brief: &'a str,
    pub(crate) criteria: &'a [String],
    pub(crate) max_tokens: NonZeroU64,
    pub(crate) wall_secs: NonZeroU32,
    pub(crate) expires_at: Timestamp,
}

/// Grants, publishes, admits and starts the approved review through the same
/// path as every other contribution. The caller holds no lock. After an error
/// nothing is tried again under another number.
pub(crate) fn start_incident_review(task: &IncidentTask<'_>) -> TeamResult<&'static str> {
    let (issuer, recipient) = (task.issuer, task.reviewer);
    // The worker runs in another directory, where a relative path would miss.
    let home = std::path::absolute(task.home).map_err(|_| TeamError::Evidence)?;
    let storage = team_storage(issuer, true)?;
    let (plans, plan_revision) = private_plan(issuer, &REVIEWING)?;
    let peer = |record: &PersonalUiaRecord| TeamPeer {
        instance: AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
                epoch: task.epoch,
            },
        },
        config_revision: record.config_revision,
    };
    let terms = WorkTerms {
        kind: AssistantContributionKind::Review,
        artifacts: Vec::new(),
        max_tokens: task.max_tokens,
        wall_secs: task.wall_secs,
    };
    let spec = ContributionSpec {
        request_id: format!("review-{}", task.occurrence),
        kind: terms.kind,
        return_schema: ReturnSchema::FindingsV1,
        brief: task.brief.to_owned(),
        criteria: task.criteria.to_vec(),
        dependencies: Vec::new(),
        artifacts: Vec::new(),
        max_tokens: terms.max_tokens,
        wall_secs: terms.wall_secs,
        deadline: task.expires_at,
    };
    let grant = PeerReadGrant {
        team_id: INCIDENT_TEAM.to_owned(),
        project: incident_project(owner_digest(&issuer.record().instance.scope)?),
        plan_id: PlanId::new(INCIDENT_PLAN),
        plan_revision,
        step: TaskId::new(INCIDENT_STEP),
        contribution_revision: NonZeroU64::MIN,
        occurrence: task.occurrence,
        issuer: peer(issuer.record()),
        recipient: peer(recipient.record()),
        artifact: task.evidence.artifact(),
        revision: NonZeroU64::MIN,
        expires_at: task.expires_at,
        // Fixed, because a ledger never changes its limit.
        team_bytes: NonZeroU64::new(MAX_TEAM_BYTES).ok_or(TeamError::Budget)?,
        revoked: false,
        work: Some(terms),
    };
    let request = ContributionRequest::for_grant(&grant, Some(Box::new(spec)));
    let authority = LocalOwner {
        issuer,
        recipient,
        records: RecordStore::new(&issuer.remote_dir().join("host")),
        plans: &plans,
        selection: TeamSelection::from(&grant),
        starting: true,
        receipt_only: false,
        asking: false,
        admitted: false,
    };
    let store = &storage.store;
    // Each step on its own, because a second grant of the same number would
    // be a conflict.
    with_retry(5, || store.replace_grant(&authority, None, &grant))?;
    let reader = EvidenceDirectory::new(&storage.evidence)?;
    with_retry(5, || {
        store.with_granted_artifact_checked(
            &authority,
            &grant,
            &grant.artifact.digest,
            |artifact, current| reader.publish_bytes(artifact, task.evidence.bytes(), current),
        )
    })?;
    // Only called while the authority holds the catalog lock on both records.
    let open = || issuer.require_new_work().is_ok() && recipient.require_new_work().is_ok();
    let submission = contribution::Submission {
        authority: &authority,
        storage: &storage,
        open: &open,
        limit: groups::team_limit(issuer, INCIDENT_TEAM).map_err(|_| TeamError::Denied)?,
    };
    with_retry(5, || {
        contribution::submit_contribution(&submission, &request)
    })?;
    let place = contribution::Launch {
        home: &home,
        remote_dir: issuer.remote_dir(),
        profile: task.profile,
        device: task.device,
        project_root: issuer.remote_dir(),
    };
    Ok(contribution::launch(&place, store, &request))
}

/// Withdraws the grant of one review and stops its work. A result which was
/// finished first stays. The caller holds the owner's catalog lock.
pub(crate) fn end_incident_review(
    target: &Target,
    occurrence: NonZeroU64,
    actor: ApprovalActor,
) -> TeamResult<()> {
    let scope = &target.record().instance.scope;
    let Some(store) = existing_ledger(target)? else {
        return Ok(());
    };
    with_retry(5, || {
        end_review(&store, scope, occurrence, actor.clone(), &|| true)
    })
}

fn end_review(
    store: &TeamContributionStore,
    scope: &AssistantScope,
    occurrence: NonZeroU64,
    actor: ApprovalActor,
    current: &dyn Fn() -> bool,
) -> TeamResult<()> {
    let Some(view) = incident_view(store, scope)? else {
        return Ok(());
    };
    let handle = |id, expected| TeamHandle {
        owner: scope,
        team_id: INCIDENT_TEAM,
        id,
        expected,
    };
    for row in &view.grants {
        if row.grant.occurrence == occurrence && !row.grant.revoked {
            store.revoke_grant(&handle(row.id, row.grant.revision), current)?;
        }
    }
    for row in &view.contributions {
        if row.receipt.request.occurrence == occurrence
            && matches!(
                row.receipt.status,
                ContributionStatus::Admitted | ContributionStatus::Pending
            )
        {
            store.stop_contribution(
                &handle(row.id, row.revision),
                actor.clone(),
                &SystemClock,
                current,
            )?;
        }
    }
    Ok(())
}

/// The private plan of this owner, created on first use.
fn private_plan(target: &Target, fixed: &PrivatePlan) -> TeamResult<(FilePlanStore, RevisionId)> {
    let identity = target
        .directory_identity()
        .map_err(|_| TeamError::Evidence)?;
    let scope = &target.record().instance.scope;
    owner_plan(target.remote_dir(), identity, scope, fixed)
}

/// As [`private_plan`], for an owner without an opened target.
fn owner_plan(
    remote_dir: &Path,
    identity: (u64, u64),
    scope: &AssistantScope,
    fixed: &PrivatePlan,
) -> TeamResult<(FilePlanStore, RevisionId)> {
    let (root, path) = owner_root(remote_dir, identity, scope, true)?.ok_or(TeamError::Evidence)?;
    let directory = private_child(&root, fixed.directory).map_err(|_| TeamError::Evidence)?;
    let path = path.join(fixed.directory);
    require_pinned(&directory, &path)?;
    FilePlanStore::with_config(&path, PlanToolConfig::enabled_defaults())
        .and_then(|plans| {
            let revision = ensure_step(&plans, &scope.tenant, fixed)?;
            Ok((plans, revision))
        })
        .map_err(|_| TeamError::Denied)
}

/// The plan for requests under a standing permission of this owner.
fn asking_plan(target: &Target) -> TeamResult<(FilePlanStore, RevisionId)> {
    private_plan(target, &ASKING)
}

/// Creates what is missing after a first or interrupted start. A finished plan
/// is never changed again, so its revision stays the one of the ledger.
fn ensure_step(
    plans: &FilePlanStore,
    tenant: &TenantId,
    fixed: &PrivatePlan,
) -> PlanResult<RevisionId> {
    let id = PlanId::new(fixed.plan);
    let step = TaskId::new(fixed.step);
    let plan = match plans.plan_by_id(&id) {
        Err(PlanError::PlanUnknown { .. }) => {
            let goal = fixed.goal.to_owned();
            plans.create_for_tenant(id.clone(), goal, Some(tenant.clone()), "harw")?;
            plans.plan_by_id(&id)?
        }
        found => found?,
    };
    let ready = PlanAction::SetStatus {
        id: step.clone(),
        status: PlanNodeStatus::Ready,
        reason: None,
    };
    let actions = match plan.nodes.iter().find(|node| node.id == step) {
        None => vec![
            PlanAction::AddNode {
                node: fixed_step(fixed),
            },
            ready,
        ],
        Some(node) if node.status == PlanNodeStatus::Draft => vec![ready],
        Some(_) => return Ok(plan.revision),
    };
    plans
        .apply_batch(&id, actions, "harw", plan.revision)
        .map(|applied| applied.revision)
}

fn fixed_step(fixed: &PrivatePlan) -> PlanNode {
    let now = time::OffsetDateTime::now_utc();
    PlanNode {
        id: TaskId::new(fixed.step),
        objective: fixed.objective.to_owned(),
        dependencies: Vec::new(),
        input_contracts: Vec::new(),
        output_contracts: Vec::new(),
        read_scope: Vec::new(),
        write_scope: Vec::new(),
        forbidden_scope: Vec::new(),
        acceptance_criteria: Vec::new(),
        invalidation_conditions: Vec::new(),
        status: PlanNodeStatus::Draft,
        evidence: Vec::new(),
        kind: fixed.kind,
        wave: None,
        assignment: None,
        parent: None,
        created_at: now,
        updated_at: now,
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
        let (bytes, _) = checked_bytes(input, evidence)?;
        self.publish_bytes(evidence, &bytes, current)
    }

    /// Writes only bytes which are exactly the approved artifact.
    fn publish_bytes(
        &self,
        evidence: &ApprovedArtifact,
        bytes: &[u8],
        current: impl Fn() -> bool,
    ) -> TeamResult<ArtifactRead> {
        let read = approved_bytes(bytes, evidence)?;
        if !current() {
            return Err(TeamError::Denied);
        }
        let name = evidence.digest.to_string();
        let outcome = write_atomic_at_checked(
            self.0.as_fd(),
            OsStr::new(&name),
            bytes,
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
    let read = approved_bytes(&bytes, evidence)?;
    Ok((bytes, read))
}

/// Refuses other content and more than the approved size.
fn approved_bytes(bytes: &[u8], evidence: &ApprovedArtifact) -> TeamResult<ArtifactRead> {
    let ceiling = evidence.max_bytes.get().min(MAX_ARTIFACT_BYTES);
    let size = u32::try_from(bytes.len()).map_err(|_| TeamError::Evidence)?;
    let digest = ContentDigest::of(bytes);
    if size > ceiling || digest != evidence.digest {
        return Err(TeamError::Evidence);
    }
    Ok(ArtifactRead {
        digest,
        bytes: size,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
    };

    use harw_fsutil::open_dir_nofollow;
    use harw_plan_bridge::team_contribution::{TeamGrantRow, asking_project, asking_team};
    use harw_protocol::uia::{AssistantInstanceId, AssistantInstanceKey};
    use harw_types::NodeId;
    use jiff::SignedDuration;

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
    fn a_restore_or_handover_ends_accepted_work_and_a_restart_does_not()
    -> Result<(), Box<dyn std::error::Error>> {
        let epoch = |value| NonZeroU64::new(value).ok_or("epoch");
        let first = requests::tests::record("one")?;
        let mut second = requests::tests::record("two")?;
        assert!(still_covered(epoch(1)?, [&first, &second]));
        second.lifecycle.minimum_epoch = Some(epoch(3)?);
        assert!(!still_covered(epoch(2)?, [&first, &second]));
        assert!(!still_covered(epoch(2)?, [&second, &first]));
        assert!(still_covered(epoch(3)?, [&first, &second]));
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

    #[test]
    fn only_the_approved_bytes_are_published() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
        let root = File::from(open_dir_nofollow(temp.path())?);
        let directory = EvidenceDirectory::new(&root)?;
        let evidence = IncidentEvidence::new(&json!({"withheld": []}))?;
        let artifact = evidence.artifact();
        let mut longer = evidence.bytes().to_vec();
        longer.push(b' ');
        for other in [&b"{}"[..], &longer] {
            assert!(matches!(
                directory.publish_bytes(&artifact, other, || true),
                Err(TeamError::Evidence)
            ));
        }
        assert!(matches!(
            directory.publish_bytes(&artifact, evidence.bytes(), || false),
            Err(TeamError::Denied)
        ));
        assert_eq!(fs::read_dir(temp.path())?.count(), 0);
        let read = directory.publish_bytes(&artifact, evidence.bytes(), || true)?;
        assert_eq!(read.bytes, artifact.max_bytes.get());
        assert_eq!(directory.read(&artifact)?, evidence.bytes());
        Ok(())
    }

    #[test]
    fn an_incident_review_uses_its_own_plan_and_no_project()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let owner = ContentDigest::of(b"owner");
        let project = incident_project(owner);
        // The test runs inside a project, which is not used instead.
        assert!(open_team_plan(home.path(), "owner", &project).is_err());
        assert_eq!(fs::read_dir(home.path())?.count(), 0);

        let path = home
            .path()
            .join("profiles/owner/session-host/remote/personal-uia-teams")
            .join(owner.to_string())
            .join(INCIDENT_PLANS);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)?;
        assert!(open_team_plan(home.path(), "owner", &project).is_err());
        assert_eq!(fs::read_dir(&path)?.count(), 0);

        let plans = FilePlanStore::with_config(&path, PlanToolConfig::enabled_defaults())?;
        let tenant = TenantId::try_from_str("tenant")?;
        let revision = ensure_step(&plans, &tenant, &REVIEWING)?;
        let found = open_team_plan(home.path(), "owner", &project)?;
        let plan = found.plan_by_id(&PlanId::new(INCIDENT_PLAN))?;
        assert_eq!(plan.revision, revision);
        Ok(())
    }

    #[test]
    fn the_review_step_is_created_once_also_after_an_interruption()
    -> Result<(), Box<dyn std::error::Error>> {
        let tenant = TenantId::try_from_str("tenant")?;
        let id = PlanId::new(INCIDENT_PLAN);
        let (mut grant, _) = occurrence(1, b"evidence", Timestamp::now())?;
        grant.plan_id = id.clone();
        grant.step = TaskId::new(INCIDENT_STEP);
        let selection = TeamSelection::from(&grant);
        let draft = || PlanAction::AddNode {
            node: fixed_step(&REVIEWING),
        };
        for (created, added) in [(false, false), (true, false), (true, true)] {
            let temp = tempfile::tempdir()?;
            let plans =
                FilePlanStore::with_config(temp.path(), PlanToolConfig::enabled_defaults())?;
            if created {
                plans.create_for_tenant(id.clone(), "goal".into(), Some(tenant.clone()), "harw")?;
            }
            if added {
                let revision = plans.plan_by_id(&id)?.revision;
                plans.apply_batch(&id, vec![draft()], "harw", revision)?;
            }
            let revision = ensure_step(&plans, &tenant, &REVIEWING)?;
            assert_eq!(ensure_step(&plans, &tenant, &REVIEWING)?, revision);
            let plan = plans.plan_by_id(&id)?;
            assert_eq!((plan.revision, plan.nodes.len()), (revision, 1));
            check_plan_step(&plan, &selection, true)?;
        }
        Ok(())
    }

    #[test]
    fn a_reserved_team_needs_its_project_and_exactly_a_review()
    -> Result<(), Box<dyn std::error::Error>> {
        let (mut grant, mut request) = review(b"first note", b"second note")?;
        assert!(granted_review(&grant)?.is_none());
        assert!(requested_review(&request)?.is_none());

        // The reserved team in an ordinary project, and the reverse.
        let project = incident_project(owner_digest(&grant.issuer.instance.key.scope)?);
        grant.team_id = INCIDENT_TEAM.into();
        request.project.clone_from(&project);
        assert!(matches!(granted_review(&grant), Err(TeamError::Denied)));
        assert!(matches!(requested_review(&request), Err(TeamError::Denied)));

        // Further artifacts, dependencies and a mere check stay refused.
        grant.project = project;
        request.team_id = INCIDENT_TEAM.into();
        assert!(matches!(granted_review(&grant), Err(TeamError::Denied)));
        assert!(matches!(requested_review(&request), Err(TeamError::Denied)));
        if let (Some(terms), Some(spec)) = (&mut grant.work, &mut request.work) {
            terms.artifacts.clear();
            spec.artifacts.clear();
        }
        let usage = granted_review(&grant)?.ok_or("grant")?;
        assert_eq!(usage.artifact, grant.artifact.digest);
        assert_eq!(usage.max_tokens.get(), 5000);
        assert!(usage.deadline == grant.expires_at);
        let usage = requested_review(&request)?.ok_or("request")?;
        assert_eq!(usage.occurrence, request.occurrence);
        grant.work = None;
        request.work = None;
        assert!(granted_review(&grant).is_err() && requested_review(&request).is_err());
        Ok(())
    }

    #[test]
    fn a_standing_permission_has_its_own_plan_and_names() -> Result<(), Box<dyn std::error::Error>>
    {
        let (mut grant, mut request) = review(b"first note", b"second note")?;
        assert!(granted_asking(&grant)?.is_none());
        assert!(requested_asking(&request)?.is_none());

        let owner = owner_digest(&grant.issuer.instance.key.scope)?;
        let team = asking_team(ContentDigest::of(b"group"), 0);
        let project = asking_project(owner);
        // One reserved name alone is never valid.
        grant.team_id.clone_from(&team);
        request.project.clone_from(&project);
        assert!(matches!(granted_asking(&grant), Err(TeamError::Denied)));
        assert!(matches!(requested_asking(&request), Err(TeamError::Denied)));

        // Nothing but the fixed statement can be shared, and no evidence.
        grant.project.clone_from(&project);
        request.team_id.clone_from(&team);
        assert!(matches!(granted_asking(&grant), Err(TeamError::Denied)));
        if let (Some(terms), Some(spec)) = (&mut grant.work, &mut request.work) {
            terms.artifacts.clear();
            spec.artifacts.clear();
        }
        assert!(matches!(granted_asking(&grant), Err(TeamError::Denied)));
        assert!(matches!(requested_asking(&request), Err(TeamError::Denied)));

        // Neither is an incident review, and the reverse.
        assert!(granted_review(&grant)?.is_none());
        grant.team_id = INCIDENT_TEAM.into();
        grant.project = incident_project(owner);
        assert!(granted_asking(&grant)?.is_none());

        // The plan is found by its reserved name, and never created here.
        let home = tempfile::tempdir()?;
        assert!(open_team_plan(home.path(), "owner", &project).is_err());
        assert_eq!(fs::read_dir(home.path())?.count(), 0);
        let path = home
            .path()
            .join("profiles/owner/session-host/remote/personal-uia-teams")
            .join(owner.to_string())
            .join(ASKING_PLANS);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)?;
        let plans = FilePlanStore::with_config(&path, PlanToolConfig::enabled_defaults())?;
        let tenant = TenantId::try_from_str("tenant")?;
        let revision = ensure_step(&plans, &tenant, &ASKING)?;
        assert_eq!(ensure_step(&plans, &tenant, &ASKING)?, revision);
        let found = open_team_plan(home.path(), "owner", &project)?;
        let plan = found.plan_by_id(&PlanId::new(ASKING_PLAN))?;
        assert_eq!((plan.revision, plan.nodes.len()), (revision, 1));
        request.plan_id = plan.id.clone();
        request.step = TaskId::new(ASKING_STEP);
        check_plan_step(&plan, &TeamSelection::from(&request), true)?;
        Ok(())
    }

    #[test]
    fn work_without_a_step_has_its_own_plan_and_names() -> Result<(), Box<dyn std::error::Error>> {
        let group = ContentDigest::of(b"group");
        for series in [0, 1, u32::MAX] {
            let team = work_team(group, series);
            assert!(team.len() <= 96);
            assert_eq!(work_group(&team), Some((group, series)));
            assert_eq!(
                harw_plan_bridge::team_contribution::asking_group(&team),
                None
            );
        }
        for other in [
            format!("harw-work-{group}"),
            format!("harw-work-{group}-01"),
            format!("harw-work-{group}-+1"),
            asking_team(group, 0),
            "travel".into(),
        ] {
            assert_eq!(work_group(&other), None, "{other}");
        }

        let (_, mut request) = review(b"first note", b"second note")?;
        let owner = owner_digest(&request.issuer.instance.key.scope)?;
        let (team, project) = (work_team(group, 0), work_project(owner));
        assert_eq!(work_owner(&project), Some(owner));
        assert_eq!(work_owner(&asking_project(owner)), None);
        // One reserved name alone is never valid.
        assert!(work_pair(&team, &project)?);
        assert!(!work_pair("travel", "trip")?);
        assert!(matches!(work_pair(&team, "trip"), Err(TeamError::Denied)));
        assert!(matches!(
            work_pair("travel", &project),
            Err(TeamError::Denied)
        ));
        // It is neither an incident review nor work under a permission.
        request.team_id = team;
        request.project.clone_from(&project);
        assert!(requested_review(&request)?.is_none());
        assert!(requested_asking(&request)?.is_none());

        // The plan is found by its reserved name, and never created here.
        let home = tempfile::tempdir()?;
        assert!(open_team_plan(home.path(), "owner", &project).is_err());
        assert_eq!(fs::read_dir(home.path())?.count(), 0);
        let path = home
            .path()
            .join("profiles/owner/session-host/remote/personal-uia-teams")
            .join(owner.to_string())
            .join(WORK_PLANS);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)?;
        let plans = FilePlanStore::with_config(&path, PlanToolConfig::enabled_defaults())?;
        let tenant = TenantId::try_from_str("tenant")?;
        let revision = ensure_step(&plans, &tenant, &WORKING)?;
        assert_eq!(ensure_step(&plans, &tenant, &WORKING)?, revision);
        let plan = open_team_plan(home.path(), "owner", &project)?
            .plan_by_id(&PlanId::new(WORKING.plan))?;
        assert_eq!((plan.revision, plan.nodes.len()), (revision, 1));
        request.plan_id = plan.id.clone();
        request.step = TaskId::new(WORKING.step);
        check_plan_step(&plan, &TeamSelection::from(&request), true)?;
        Ok(())
    }

    #[test]
    fn an_occurrence_is_never_used_twice() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(free_occurrence(None)?, NonZeroU64::MIN);
        let mut view = TeamLedgerView {
            team_id: INCIDENT_TEAM.into(),
            grants: Vec::new(),
            contributions: Vec::new(),
        };
        for number in 1..=MAX_INCIDENT_REVIEWS as u64 {
            assert_eq!(free_occurrence(Some(&view))?.get(), number);
            let (grant, _) = occurrence(number, b"evidence", Timestamp::now())?;
            view.grants.push(TeamGrantRow {
                id: grant.artifact.digest,
                grant,
            });
        }
        assert!(matches!(
            free_occurrence(Some(&view)),
            Err(TeamError::Budget)
        ));

        // Number 1 never reached the ledger and 3 never got its work.
        view.grants
            .retain(|row| matches!(row.grant.occurrence.get(), 2 | 3));
        assert_eq!(free_occurrence(Some(&view))?.get(), 4);
        Ok(())
    }

    #[test]
    fn a_withdrawn_review_loses_its_grant_and_its_work() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let store = TeamContributionStore::open(&temp.path().join("ledger"))?;
        let workspace = temp.path().join("evidence");
        fs::create_dir(&workspace)?;
        fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700))?;
        let (mut grant, mut request) = review(b"first note", b"second note")?;
        grant.team_id = INCIDENT_TEAM.into();
        request.team_id = INCIDENT_TEAM.into();
        let scope = grant.issuer.instance.key.scope.clone();
        let actor = ApprovalActor::Operator {
            id: "owner-device".into(),
        };
        let end = |number| end_review(&store, &scope, number, actor.clone(), &|| true);
        // Without a ledger there is nothing to end.
        end(NonZeroU64::MIN)?;
        store.replace_grant(&CurrentOwner, None, &grant)?;
        store.submit_work(&CurrentOwner, &workspace, &request, None)?;

        end(NonZeroU64::new(2).ok_or("number")?)?;
        let view = incident_view(&store, &scope)?.ok_or("ledger")?;
        assert!(!view.grants[0].grant.revoked);
        for _ in 0..2 {
            end(NonZeroU64::MIN)?;
            let view = incident_view(&store, &scope)?.ok_or("ledger")?;
            assert!(view.grants[0].grant.revoked);
            assert!(matches!(
                view.contributions[0].receipt.status,
                ContributionStatus::Cancelled { started: false }
            ));
        }
        Ok(())
    }

    #[test]
    fn a_project_with_its_own_memory_has_no_team_plans() -> Result<(), Box<dyn std::error::Error>> {
        use crate::runtime_entry::memory_fixture::World;

        let world = World::new()?;
        let open = world.folder("open")?;
        let closed = world.isolated("canary-closed")?;
        for folder in [&open, &closed] {
            fs::create_dir_all(folder.join(".harw/plans").join(crate::DEFAULT_PLAN_SPACE))?;
            fs::write(
                folder.join(".harw/config.toml"),
                "[tools.plan]\nenabled = true\npersist = true\n",
            )?;
            harw_home::trust::trust_project(&world.home, folder)?;
        }
        let locate = |folder: &Path| {
            let key = harw_home::project::project_key(folder);
            plan_location(&world.home, "default", folder, &key)
        };
        for damaged in [false, true] {
            if damaged {
                world.damage_registry()?;
            }
            assert!(locate(&open)?.0.starts_with(&open));
            let Err(text) = locate(&closed) else {
                return Err("the project was not refused".into());
            };
            assert!(text.contains("memory") && !text.contains("canary"));
        }
        Ok(())
    }
}
