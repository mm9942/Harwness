//! Exercise the local Owner command with real receipt, grant and approval stores.

use clap::Parser as _;
use harw_session_store::ApprovalRecord;
use harw_types::{ReviewDecision, SystemClock};

use super::*;
use super::super::{
    OwnerAdmission, device_approval_id,
    launch::{LaunchOutcome, start_with_spawner},
    read_source, require_device_approval, run_json_with_launcher,
};

const DELEGATE: &[AssistantCapability] = &[
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
    AssistantCapability::SendMessage,
    AssistantCapability::ObserveActivity,
    AssistantCapability::DelegateTasks,
];

struct Fixture {
    owner: OwnerFixture,
    target: Target,
    expiry: Timestamp,
    document: PathBuf,
    spec: PathBuf,
}

fn set_approval_opt_in(remote: &Path, enabled: bool) -> TestResult {
    let registry = DeviceRegistry::new(remote);
    let mut devices = registry.records()?;
    let device = DeviceId::try_from_str(ORIGIN)?;
    let origin = devices
        .iter_mut()
        .find(|row| row.device == device)
        .ok_or("missing fixture Owner")?;
    origin.approve_optin = enabled;
    let text = devices
        .iter()
        .map(DeviceRecord::render)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(
        remote.join(harw_node_listener::identity::REGISTRY_FILE),
        format!("{text}\n"),
    )?;
    Ok(())
}

impl Fixture {
    fn open(root: &Path) -> TestResult<Self> {
        let owner = owner_fixture(root)?;
        // Only the synthetic originating Owner opts in to remote approval.
        set_approval_opt_in(&owner.remote, true)?;
        let device = DeviceId::try_from_str(ORIGIN)?;
        let records = RecordStore::new(&owner.remote.join("host"));
        let epoch = NonZeroU64::new(records.next_epoch()?).ok_or("missing epoch")?;
        let target = owner
            .authhub
            .block_on(Target::open(&owner.home, &device, Some(INSTANCE)))?;
        let source = write_completed_turn(
            &target.instance_dir(),
            &owner.record,
            instance(&owner.record, epoch),
            target.member(),
        )?;
        let document = root.join("receipt.json");
        fs::write(&document, source.encode_document()?)?;
        let workspace = root.join("workspace");
        fs::create_dir(&workspace)?;
        fs::write(workspace.join("README.md"), "# Fixture\n\n## Usage\n")?;
        harw_home::trust::trust_project(&owner.home, &workspace)?;
        let now = Timestamp::now();
        let expiry = now.checked_add(SignedDuration::from_secs(3600))?;
        let spec = root.join("cycle.json");
        fs::write(
            &spec,
            serde_json::to_vec(&cycle_spec(&workspace, now, expiry)?)?,
        )?;
        Ok(Self {
            owner,
            target,
            expiry,
            document,
            spec,
        })
    }

    fn replace_grant(&self, previous: NonZeroU64) -> TestResult<NonZeroU64> {
        let grants = PersonalUiaGrantStore::from_directory(
            open_private(&self.target.instance_dir().join("grants"))?,
            read_source(&self.document)?.instance,
            self.owner.registry.clone(),
        )?;
        Ok(self
            .target
            .with_current_work_directory_at_live_epoch(|_, _, _, _| {
                grants.try_publish_coordinator_grant(
                    self.target.member(),
                    Some(previous),
                    self.expiry,
                    DELEGATE,
                )
            })?)
    }

    fn run(&self, command: &str, confirmation: Option<&str>) -> TestResult<Value> {
        let mut arguments = vec![
            "harw",
            "--json",
            "--home",
            self.owner.home.to_str().ok_or("home")?,
            "uia",
            "cycle-personal",
            "--device",
            ORIGIN,
            "--instance",
            INSTANCE,
            command,
            "--source",
            self.document.to_str().ok_or("source")?,
            "--spec",
            self.spec.to_str().ok_or("spec")?,
        ];
        if let Some(token) = confirmation {
            arguments.extend_from_slice(&["--confirm", token]);
        }
        let cli = Cli::try_parse_from(arguments)?;
        let Some(Command::Uia {
            action: UiaAction::CyclePersonal(args),
        }) = cli.command
        else {
            return Err("wrong command".into());
        };
        let launched = std::cell::Cell::new(false);
        let result = run_json_with_launcher(&cli.global, args, |_, _, _, _, _, _| {
            launched.set(true);
            Ok(LaunchOutcome::Requested)
        });
        assert!(!launched.get());
        Ok(result?)
    }

    fn review(&self, preview: &Value) -> TestResult<TriggerCycleReview> {
        let payload = &preview["review"];
        let request: TriggerCycleRequest = serde_json::from_value(payload["request"].clone())?;
        let root = Path::new(
            payload["canonical_root"]
                .as_str()
                .ok_or("missing workspace")?,
        );
        let workspace = resolve_workspace(&self.owner.home, &request.key.tenant, root)?;
        let review = TriggerCycleReview::prepare(request, &workspace, &local_owner())?;
        assert_eq!(review.approval_payload(), payload);
        Ok(review)
    }

    fn assert_not_admitted(&self, review: &TriggerCycleReview) -> TestResult {
        let jobs = JobStore::new(&self.owner.profile);
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
        let triggers = TriggerAdmissionStore::new(&self.target.instance_dir());
        assert!(triggers.get(&review.schedule().key)?.is_none());
        let work = review.schedule().occurrence_id().ok_or("missing WorkId")?;
        if let Some(store) = harw_job_store::RecordStore::<()>::open_existing_ambient(jobs.root())?
        {
            assert!(
                store
                    .read_sidecar("personal-cycle-launches", work.as_str())?
                    .is_none()
            );
        }
        Ok(())
    }
}

fn token(preview: &Value) -> TestResult<&str> {
    preview["confirmation"]
        .as_str()
        .ok_or_else(|| "missing confirmation".into())
}

#[test]
fn prepare_for_device_requires_delegation_and_never_admits_or_launches() -> TestResult {
    let root = tempfile::tempdir()?;
    let fixture = Fixture::open(root.path())?;
    let send = fixture.target.apply_fixture_grant(
        fixture.expiry,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
            AssistantCapability::ObserveActivity,
        ],
    )?;
    assert_eq!(fixture.run("submit", None)?["state"], "preview");
    assert!(fixture.run("prepare-for-device", None).is_err());

    let revision = fixture.replace_grant(send)?;
    let submit = fixture.run("submit", None)?;
    let preview = fixture.run("prepare-for-device", None)?;
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["action"], "prepare_for_device");
    assert_eq!(preview["device"], ORIGIN);
    assert_eq!(submit["work_id"], preview["work_id"]);
    assert_ne!(token(&submit)?, token(&preview)?);
    assert_ne!(
        submit["review"]["request"]["source"],
        preview["review"]["request"]["source"]
    );
    assert!(
        fixture
            .run("prepare-for-device", Some(token(&submit)?))
            .is_err()
    );
    assert!(fixture.run("submit", Some(token(&preview)?)).is_err());

    let review = fixture.review(&preview)?;
    let request = &review.request().approval;
    let source = read_source(&fixture.document)?;
    let member = fixture.target.member();
    assert_eq!(
        request.request,
        device_approval_id(&source, member, revision)?
    );
    assert_eq!(request.request.as_str(), request.call.as_str());
    let mut stale = source.clone();
    stale.instance.coordinator.epoch = stale
        .instance
        .coordinator
        .epoch
        .checked_add(1)
        .ok_or("epoch overflow")?;
    assert_ne!(
        request.request,
        device_approval_id(&stale, member, revision)?
    );
    let mut rebound = member.clone();
    rebound.issued_revision += 1;
    assert_ne!(
        request.request,
        device_approval_id(&source, &rebound, revision)?
    );
    let mut rotated = member.clone();
    rotated.key_fingerprint[0] ^= 1;
    assert_ne!(
        request.request,
        device_approval_id(&source, &rotated, revision)?
    );
    let approvals = ApprovalStore::new(&fixture.target.instance_dir());
    let work = review.schedule().occurrence_id().ok_or("missing WorkId")?;
    let jobs = JobStore::new(&fixture.owner.profile);
    assert!(
        approvals
            .payload(&request.session, &request.request)?
            .is_none()
    );
    assert!(execution::Prepared::read(&jobs, &work).is_err());
    fixture.assert_not_admitted(&review)?;

    let prepared = fixture.run("prepare-for-device", Some(token(&preview)?))?;
    assert_eq!(prepared["state"], "prepared_for_device");
    assert_eq!(prepared["approval_digest"], preview["approval_digest"]);
    assert_eq!(prepared["work_id"], preview["work_id"]);
    assert_eq!(prepared["launch"], "not_requested");
    assert_eq!(
        execution::Prepared::read(&jobs, &work)?.source(),
        review.request().source
    );
    require_device_approval(&approvals, &review)?;
    let decision = approvals.resolution(&request.session, &request.request)?;
    assert_eq!(
        prepared,
        fixture.run("prepare-for-device", Some(token(&preview)?))?
    );
    assert_eq!(
        decision,
        approvals.resolution(&request.session, &request.request)?
    );

    // Regranting the same capabilities cannot retarget the original WorkId.
    let renewed = fixture.replace_grant(revision)?;
    assert_ne!(revision, renewed);
    assert!(
        fixture
            .run("prepare-for-device", Some(token(&preview)?))
            .is_err()
    );
    let fresh = fixture.run("prepare-for-device", None)?;
    assert_eq!(fresh["work_id"], preview["work_id"]);
    assert!(
        fixture
            .run("prepare-for-device", Some(token(&fresh)?))
            .is_err()
    );
    let new_id = device_approval_id(&source, member, renewed)?;
    assert_ne!(request.request, new_id);
    assert!(approvals.resolution(&request.session, &new_id)?.is_none());
    fixture.assert_not_admitted(&review)
}

#[test]
fn device_approval_refuses_changed_payload_even_for_the_same_work_and_receipt() -> TestResult {
    let root = tempfile::tempdir()?;
    let fixture = Fixture::open(root.path())?;
    fixture
        .target
        .apply_fixture_grant(fixture.expiry, DELEGATE)?;
    let original = fixture.run("prepare-for-device", None)?;
    fixture.run("prepare-for-device", Some(token(&original)?))?;
    let mut spec: Value = serde_json::from_slice(&fs::read(&fixture.spec)?)?;
    spec["token_budget"] = json!(1024);
    fs::write(&fixture.spec, serde_json::to_vec(&spec)?)?;
    let changed = fixture.run("prepare-for-device", None)?;
    assert_eq!(original["work_id"], changed["work_id"]);
    assert_eq!(
        original["review"]["request"]["approval"],
        changed["review"]["request"]["approval"],
    );
    assert_ne!(original["approval_digest"], changed["approval_digest"]);
    assert!(
        fixture
            .run("prepare-for-device", Some(token(&original)?))
            .is_err()
    );
    assert!(
        fixture
            .run("prepare-for-device", Some(token(&changed)?))
            .is_err()
    );
    let approvals = ApprovalStore::new(&fixture.target.instance_dir());
    assert!(require_device_approval(&approvals, &fixture.review(&changed)?).is_err());
    let original = fixture.review(&original)?;
    require_device_approval(&approvals, &original)?;
    fixture.assert_not_admitted(&original)
}

#[test]
fn device_preparation_cannot_replace_a_prior_rejection() -> TestResult {
    let root = tempfile::tempdir()?;
    let fixture = Fixture::open(root.path())?;
    fixture
        .target
        .apply_fixture_grant(fixture.expiry, DELEGATE)?;
    let preview = fixture.run("prepare-for-device", None)?;
    let review = fixture.review(&preview)?;
    let reference = &review.request().approval;
    let approvals = ApprovalStore::new(&fixture.target.instance_dir());
    let record = ApprovalRecord {
        request: reference.request.clone(),
        session: reference.session.clone(),
        call_id: reference.call.clone(),
        actor: ApprovalActor::Operator {
            id: review.operator().to_owned(),
        },
        issued_at: Timestamp::now(),
        tenant: Some(review.request().key.tenant.clone()),
    };
    approvals.issue_with_payload(&record, review.approval_payload())?;
    let denied = approvals.resolve(
        &record.session,
        &record.request,
        ReviewDecision::Rejected,
        None,
        &record.actor,
        &SystemClock,
    )?;
    assert!(
        fixture
            .run("prepare-for-device", Some(token(&preview)?))
            .is_err()
    );
    assert!(require_device_approval(&approvals, &review).is_err());
    assert_eq!(
        approvals.resolution(&record.session, &record.request)?,
        Some(denied)
    );
    let work = review.schedule().occurrence_id().ok_or("missing WorkId")?;
    assert!(execution::Prepared::read(&JobStore::new(&fixture.owner.profile), &work).is_err());
    fixture.assert_not_admitted(&review)
}

#[test]
fn prepared_device_work_rejects_an_earlier_submit_and_all_recovery_paths() -> TestResult {
    let root = tempfile::tempdir()?;
    let fixture = Fixture::open(root.path())?;
    fixture.target.apply_fixture_grant(fixture.expiry, DELEGATE)?;
    let submit = fixture.run("submit", None)?;
    let device = fixture.run("prepare-for-device", None)?;
    fixture.run("prepare-for-device", Some(token(&device)?))?;
    let local = fixture.review(&submit)?;
    let reserved = fixture.review(&device)?;
    let work = reserved.schedule().occurrence_id().ok_or("work")?;
    assert_eq!(local.schedule().occurrence_id().as_ref(), Some(&work));

    // A genuine older confirmation of the local submit must not publish
    // a second, unusable decision after the device reservation.
    assert!(fixture.run("submit", Some(token(&submit)?)).is_err());
    let approvals = ApprovalStore::new(&fixture.target.instance_dir());
    let reference = &local.request().approval;
    assert!(
        approvals
            .resolution(&reference.session, &reference.request)?
            .is_none()
    );
    assert!(
        approvals
            .payload(&reference.session, &reference.request)?
            .is_none()
    );
    require_device_approval(&approvals, &reserved)?;

    let home = &fixture.owner.home;
    let trigger = &reserved.schedule().key.trigger;
    for command in ["recover", "export"] {
        let args = [command, "--trigger", trigger.as_str(), "--work", work.as_str()];
        assert!(invoke(home, ORIGIN, &args).is_err());
    }
    let pending = [
        "recover-pending",
        "--trigger",
        trigger.as_str(),
        "--work",
        work.as_str(),
        "--approval-id",
        reserved.request().approval.request.as_str(),
        "--source",
        fixture.document.to_str().ok_or("source")?,
    ];
    assert!(invoke(home, ORIGIN, &pending).is_err());
    let jobs = JobStore::new(&fixture.owner.profile);
    let missing = match jobs.get(&work) {
        Err(error @ SessionStoreError::JobNotFound { .. }) => HostError::from(error),
        _ => return Err("unconfirmed work must have no job".into()),
    };
    let mut launches = 0;
    for explicit_recovery in [false, true] {
        let start = start_with_spawner(
            home,
            &fixture.target,
            &jobs,
            trigger,
            &work,
            explicit_recovery,
            |_, _, _, _, _| {
                launches += 1;
                Ok(())
            },
        );
        assert!(matches!(start, Err(ref error) if error == &missing));
    }
    assert_eq!(launches, 0);
    fixture.assert_not_admitted(&reserved)
}

#[test]
fn delegated_execution_rechecks_approval_opt_in_with_an_unchanged_send_grant() -> TestResult {
    use harw_plan_bridge::trigger_cycle::PersonalTriggerCycles;

    let root = tempfile::tempdir()?;
    let fixture = Fixture::open(root.path())?;
    let target = &fixture.target;
    let revision = target.apply_fixture_grant(fixture.expiry, DELEGATE)?;
    let preview = fixture.run("prepare-for-device", None)?;
    fixture.run("prepare-for-device", Some(token(&preview)?))?;
    let review = fixture.review(&preview)?;
    let work = review.schedule().occurrence_id().ok_or("work")?;
    let trigger = &review.schedule().key.trigger;
    let home = &fixture.owner.home;
    let jobs = JobStore::new(&fixture.owner.profile);
    let approvals = ApprovalStore::new(&target.instance_dir());
    let triggers = TriggerAdmissionStore::new(&target.instance_dir());
    let cycles = PersonalTriggerCycles::new(&approvals, &triggers, &jobs);
    let cwd = root.path().join("workspace");
    let workspace = resolve_workspace(home, &review.request().key.tenant, &cwd)?;
    let principal = local_owner();
    // Exercise the post-confirmation state with a genuine, admitted Ready
    // job and the exact device binding that preparation persisted.
    target.with_current_catalog(|catalog, record| {
        let epoch = read_source(&fixture.document)
            .map_err(as_host_error)?
            .instance
            .coordinator
            .epoch;
        RecordStore::new(&fixture.owner.remote.join("host"))
            .with_stable_epoch(epoch.get(), || {
                target.with_current_delegate_grant(epoch, revision, fixture.expiry, || {
                    catalog.with_exact_records(&[record], || {
                        require_device_approval(&approvals, &review)?;
                        let authority = OwnerAdmission {
                            workspace: &workspace,
                            principal: &principal,
                            now: Timestamp::now(),
                            review: &review,
                        };
                        let admitted = cycles.submit(&authority, &review).map_err(as_host_error)?;
                        assert!(admitted.admitted() && admitted.work_id() == &work);
                        Ok(())
                    })
                })
            })
            .ok_or(HostError::Revoked)?
    })?;
    let job = jobs.get(&work)?;
    assert!(harw_plan_bridge::cycle_job::needs_personal_launcher(&job));
    let prepared = execution::Prepared::read(&jobs, &work)?;
    prepared.with_current(home, &cwd, &jobs, target, &job, || Ok(()))?;
    let mut launches = 0;
    let mut attempt = || {
        start_with_spawner(home, target, &jobs, trigger, &work, true, |_, _, _, _, _| {
            launches += 1;
            Ok(())
        })
    };
    assert!(matches!(attempt(), Ok(LaunchOutcome::Requested)));
    set_approval_opt_in(&fixture.owner.remote, false)?;
    target.with_current_catalog(|_, _| {
        assert_eq!(target.current_send_grant()?.revision, revision);
        assert!(target.current_delegate_grant().is_err());
        Ok(())
    })?;
    assert!(attempt().is_err());
    assert_eq!(launches, 1);
    let mut executed = false;
    assert!(
        prepared
            .with_current(home, &cwd, &jobs, target, &job, || {
                executed = true;
                Ok(())
            })
            .is_err()
    );
    assert!(!executed);
    assert_eq!(jobs.get(&work)?, job);
    Ok(())
}
