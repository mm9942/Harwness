//! Explicit owner team actions and bounded local evidence verification.

use std::{
    ffi::OsStr,
    fs::File,
    io::Read,
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, atomic::write_atomic_at_checked,
    ensure_owned_directory, ensure_private_regular, open_beneath, open_nofollow,
};
use harw_plan::{FilePlanStore, Plan, PlanId, PlanNodeKind, PlanNodeStatus, RevisionId, TaskId};
use harw_plan_bridge::team_contribution::{
    ApprovedArtifact, ApprovedArtifactReader, ArtifactRead, ContributionRequest,
    MAX_ARTIFACT_BYTES, PeerReadGrant, TeamAuthority, TeamContributionStore, TeamError, TeamPeer,
    TeamResult,
};
use harw_session_host::{HostError, record::RecordStore, uia_catalog::PersonalUiaRecord};
use harw_types::{Clock, ContentDigest, DeviceId, SystemClock};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::Target,
    personal_uia_provision::{open_private, private_child},
};

const MAX_SPEC_BYTES: u32 = 8 * 1024;

#[cfg(feature = "onion-internal-probe")]
pub(crate) mod peer;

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
    /// Authorize, revise or revoke one exact read-only contribution.
    Grant {
        /// Exact owner-reviewed PeerReadGrant JSON.
        #[arg(long)]
        spec: PathBuf,
        /// Expected preceding grant revision. Omit only when creating it.
        #[arg(long)]
        expected: Option<NonZeroU64>,
    },
    /// Publish exactly the shared bytes named in a current owner grant.
    Publish {
        #[arg(long)]
        spec: PathBuf,
        /// File explicitly provided as shared evidence by the owner.
        #[arg(long)]
        from: PathBuf,
    },
    /// Verify one shared artifact for the selected assistant pair.
    Contribute {
        /// Exact ContributionRequest JSON for the designated plan step.
        #[arg(long)]
        spec: PathBuf,
    },
    /// Cancel one unstarted contribution and return its durable receipt.
    ///
    /// An admitted contribution keeps its status and budget. Use `receipt`
    /// with the same request to check an uncertain outcome.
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
    Contribute(ContributionRequest),
    Cancel(Box<PeerReadGrant>, ContributionRequest),
    Receipt(ContributionRequest),
}

impl TeamOperation {
    fn from_args(command: TeamCommand) -> Result<Self, String> {
        Ok(match command {
            TeamCommand::Grant { spec, expected } => Self::Grant(read_spec(&spec)?, expected),
            TeamCommand::Publish { spec, from } => Self::Publish(read_spec(&spec)?, from),
            TeamCommand::Contribute { spec } => Self::Contribute(read_spec(&spec)?),
            TeamCommand::Cancel { grant, spec } => {
                Self::Cancel(Box::new(read_spec(&grant)?), read_spec(&spec)?)
            }
            TeamCommand::Receipt { spec } => Self::Receipt(read_spec(&spec)?),
            #[cfg(feature = "onion-internal-probe")]
            TeamCommand::Peer(_) => return Err("Peer work requires its own admission.".into()),
        })
    }

    fn selection(&self) -> TeamSelection {
        match self {
            Self::Grant(grant, _) | Self::Publish(grant, _) => grant.into(),
            Self::Contribute(request) | Self::Cancel(_, request) | Self::Receipt(request) => {
                request.into()
            }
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
    #[cfg(feature = "onion-internal-probe")]
    if let TeamCommand::Peer(command) = args.command {
        return peer::execute(global, &home, &profile, &device, command);
    }
    let operation = TeamOperation::from_args(args.command)?;
    let selection = operation.selection();
    let plans = open_team_plan(&home, &profile, &selection.project)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let (issuer, recipient) = runtime.block_on(async {
        tokio::try_join!(
            Target::open(
                &home,
                &device,
                Some(selection.issuer.instance.key.instance_id.as_str())
            ),
            Target::open(
                &home,
                &device,
                Some(selection.recipient.instance.key.instance_id.as_str())
            ),
        )
    })?;
    if issuer.profile_name() != profile || recipient.profile_name() != profile {
        return Err("The local gateway profile changed.".into());
    }
    let records = RecordStore::new(&issuer.remote_dir().join("host"));
    let authority = LocalOwner {
        issuer: &issuer,
        recipient: &recipient,
        records,
        plans: &plans,
        selection,
        starting: matches!(&operation, TeamOperation::Contribute(_)),
        receipt_only: matches!(&operation, TeamOperation::Receipt(_)),
    };
    let creates_ledger = matches!(&operation, TeamOperation::Grant(..));
    let (store, evidence) = authority
        .with_current(false, || team_storage(&issuer, creates_ledger))
        .map_err(|error| error.to_string())?;
    let output =
        run(operation, &store, &evidence, &authority).map_err(|error| error.to_string())?;
    let text = serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text, output)
}

fn open_team_plan(
    home: &Path,
    profile: &str,
    required_project: &str,
) -> Result<FilePlanStore, String> {
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let project =
        harw_home::project::discover_project(&cwd, &[]).map_err(|error| error.to_string())?;
    let project_key = harw_home::project::project_key(&project.root);
    if required_project != project_key {
        return Err(format!(
            "Team specification requires the current project key {project_key}."
        ));
    }
    let layers = harw_home::paths::config_layers_report_at_profile(home, profile, &cwd)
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
    FilePlanStore::with_config(&plan_path, plan_config).map_err(|error| error.to_string())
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
                    self.receipt_only,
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
}

fn with_team_epoch<T>(
    remote: &Path,
    records: &RecordStore,
    requested: NonZeroU64,
    receipt_only: bool,
    effect: impl FnOnce() -> Result<T, HostError>,
) -> Result<T, HostError> {
    let current = records.durable_epoch()?;
    if requested > current || (!receipt_only && requested != current) {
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

fn team_storage(target: &Target, create: bool) -> TeamResult<(TeamContributionStore, File)> {
    let scope = serde_json::to_vec(&("harw.team.owner/v1", &target.record().instance.scope))?;
    let owner = ContentDigest::of(&scope).to_string();
    let remote = open_private(target.remote_dir()).map_err(|_| TeamError::Evidence)?;
    let meta = remote.metadata().map_err(|_| TeamError::Evidence)?;
    if (meta.dev(), meta.ino())
        != target
            .directory_identity()
            .map_err(|_| TeamError::Evidence)?
    {
        return Err(TeamError::Denied);
    }
    let child = |parent: &File, name: &str| {
        if create {
            private_child(parent, name)
        } else {
            open_team_directory(parent, name)
        }
        .map_err(|_| TeamError::Evidence)
    };
    let teams = child(&remote, "personal-uia-teams")?;
    let owner_root = child(&teams, &owner)?;
    let ledger = child(&owner_root, "ledger")?;
    let evidence = child(&owner_root, "evidence")?;
    let ledger_path = target
        .remote_dir()
        .join("personal-uia-teams")
        .join(owner)
        .join("ledger");
    let canonical = open_private(&ledger_path).map_err(|_| TeamError::Evidence)?;
    let pinned = ledger.metadata().map_err(|_| TeamError::Evidence)?;
    let current = canonical.metadata().map_err(|_| TeamError::Evidence)?;
    if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
        return Err(TeamError::Denied);
    }
    let store = if create {
        TeamContributionStore::open(&ledger_path)?
    } else {
        TeamContributionStore::open_existing(&ledger_path)?
    };
    Ok((store, evidence))
}

fn open_team_directory(parent: &File, name: &str) -> std::io::Result<File> {
    let directory = harw_fsutil::open_dir_at(parent.as_fd(), Path::new(name))?;
    ensure_owned_directory(&directory)?;
    if directory.metadata()?.mode() & 0o077 != 0 {
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    Ok(directory)
}

fn run(
    command: TeamOperation,
    store: &TeamContributionStore,
    evidence_directory: &File,
    authority: &impl TeamAuthority,
) -> TeamResult<Value> {
    let reader = EvidenceDirectory::new(evidence_directory)?;
    match command {
        TeamOperation::Grant(grant, expected) => store
            .replace_grant(authority, expected, &grant)
            .map(|()| json!({"revision": grant.revision, "revoked": grant.revoked})),
        TeamOperation::Publish(grant, from) => {
            store.with_approved_artifact_checked(authority, &grant, |artifact, current| {
                reader
                    .publish(artifact, &from, current)
                    .and_then(|read| serde_json::to_value(read).map_err(TeamError::from))
            })
        }
        TeamOperation::Contribute(request) => store
            .execute(authority, &reader, &request)
            .and_then(|receipt| serde_json::to_value(receipt).map_err(TeamError::from)),
        TeamOperation::Cancel(grant, request) => store
            .cancel_before_dispatch(authority, &grant, &request)
            .and_then(|receipt| serde_json::to_value(receipt).map_err(TeamError::from)),
        TeamOperation::Receipt(request) => store
            .receipt(authority, &request)
            .and_then(|receipt| serde_json::to_value(receipt).map_err(TeamError::from)),
    }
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
        let name = evidence.digest.to_string();
        let input = open_beneath(self.0.as_fd(), Path::new(&name), OpenMode::read_only())
            .map_err(|_| TeamError::Evidence)?;
        ensure_private_regular(&input).map_err(|_| TeamError::Evidence)?;
        checked_bytes(input, evidence).map(|(_, read)| read)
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

    use super::*;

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
    fn only_observation_accepts_the_original_epoch_after_a_local_restart()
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
