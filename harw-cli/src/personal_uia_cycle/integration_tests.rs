//! The local command reads the real durable formats with a private test AuthHub socket.

use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::Write as _,
    num::NonZeroU64,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};
use clap::Parser as _;
use harw_core::durable_job_runner::JobSuccessAuthority as _;
use harw_fsutil::OpenMode;
use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_node_transport::node_key_fingerprint;
use harw_plan_bridge::{
    LeaseLivenessGuard as _,
    cycle_job::IntentCycleJobInput,
    trigger_cycle::{TriggerCycleRequest, TriggerCycleReview},
};
use harw_protocol::{
    ClientCaps,
    items::{AssistantMessageItem, ContentPart, TurnItem, UserMessageItem},
    uia::{
        AssistantCapability, AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef,
        AssistantJobStatusRequest, AssistantOwnerWorkReference, AssistantScope, DefinitionRef,
    },
};
use harw_session_host::{
    AssistantGrantAuthority, HostError, PersonalUiaReceiptRequest,
    canonical_persistent_uia_user_message_id,
    identity::{ClientIdentity, ConnectionId},
    membership::VerifiedUserMembership,
    read_persistent_uia_completed_receipt,
    record::RecordStore,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaModelRoute, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantStore,
};
use harw_session_store::{
    ApprovalStore, ClaimRequest, JobListQuery, JobStore, RecordKind, SessionStoreError,
    TranscriptRecord, TranscriptStore, TriggerAdmissionStore,
};
use harw_tui::WorkDriverLaunchPhase;
use harw_types::{
    ApprovalActor, AuthStrength, ContentDigest, DeviceId, IngressSurface, ItemId, MessagePhase,
    ModelId, NodeId, PermissionTier, Principal, PrincipalKind, ProviderId, SessionId, TenantId,
    ThreadRef, TrustZone, WorkId,
};
use http_body_util::Full;
use hyper::{StatusCode, body::Bytes, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::{
    approve_once, as_host_error, execution, instance, local_owner, resolve_workspace, run_json,
    trigger_key,
};
use crate::{
    admin::membership::Registry,
    cli::{Cli, Command, UiaAction},
    personal_uia_grant::Target,
    personal_uia_provision::{INVALID_CONFIRMATION, STORE, open_private},
    session_listener::PEERS_FILE,
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::{CONFIG_FILE, Config, FLEET_FILE, StoreSlot},
};

#[path = "../personal_uia_memory/correction/integration.rs"]
mod memory_corrections;
#[path = "../personal_uia_workbench/integration.rs"]
mod notebook;
#[path = "../personal_uia_capabilities/activity/control_tests.rs"]
mod personal_driver_control;
#[path = "../personal_uia_tasks/host_tests.rs"]
mod personal_tasks;
#[path = "prepare_for_device_tests.rs"]
mod prepare_for_device;
#[path = "../personal_uia_model/integration.rs"]
mod profile_model;
#[path = "reflection_tests.rs"]
mod reflection;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const OWNER: &str = "u_10000000000000000000000000000000";
pub(super) const ORIGIN: &str = "cycle-fixture-origin";
pub(super) const OTHER_DEVICE: &str = "cycle-fixture-second";
pub(super) const COORDINATOR: &str = "cycle-fixture-coordinator";
pub(super) const OBJECTIVE: &str = "Check whether the fixture README has a Usage heading.";
const INSTANCE: &str = "cycle-fixture-uia";
const TRIGGER: &str = "fixture-readme";
const PENDING_TRIGGER: &str = "pending-fixture-work";
pub(super) const PERSONAL_PROVIDER: &str = "cycle-fixture-pinned-provider";
pub(super) const PERSONAL_MODEL: &str = "cycle-fixture-pinned-model";
const DEFAULT_PROVIDER: &str = "cycle-fixture-default-provider";
const DEFAULT_MODEL: &str = "cycle-fixture-default-model";
const PINNED_ENDPOINT: &str = "http://127.0.0.1:39101/v1";
const REPLACEMENT_ENDPOINT: &str = "http://127.0.0.1:39102/v1";

pub(super) struct OwnerFixture {
    pub(super) home: PathBuf,
    pub(super) profile: PathBuf,
    pub(super) remote: PathBuf,
    pub(super) authhub: tokio::runtime::Runtime,
    personal_provider_file: PathBuf,
    registry: Arc<Registry>,
    pub(super) record: PersonalUiaRecord,
}

pub(super) fn owner_fixture(root: &Path) -> TestResult<OwnerFixture> {
    let home = root.join("home");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    let remote = profile.join(STATE_DIR_NAME).join("remote");
    let state = remote.join(STORE);
    for path in [
        state.join("catalog"),
        state.join("transcripts"),
        state.join("grants"),
        remote.join("host"),
    ] {
        DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    }
    let socket = root.join("public-key.sock");
    let public_key = synthetic_key(30)?;
    let authhub = serve_public_key(&socket, public_key.clone())?;
    fs::write(
        home.join("config.toml"),
        format!(
            "[session_listener]\nenabled = true\nonion = true\nonion_only = true\nnode_id = {COORDINATOR:?}\n\n[infrastructure]\nauth_socket = {:?}\n",
            socket.to_str().ok_or("test socket must use UTF-8")?,
        ),
    )?;
    let personal_provider_file = configure_routes(&profile)?;
    let tenant = TenantId::try_from_str("cycle-fixture-tenant")?;
    let registry = enroll_fixture(&remote, &tenant)?;
    let record = publish_catalog(&remote, &tenant, &public_key)?;
    Ok(OwnerFixture {
        home,
        profile,
        remote,
        authhub,
        personal_provider_file,
        registry,
        record,
    })
}

/// Set the stored switch directly. The reviewed command has its own test.
fn pause_work(target: &Target, paused: bool) -> TestResult {
    let epoch = RecordStore::new(&target.remote_dir().join("host")).durable_epoch()?;
    target.with_current_catalog(|catalog, record| {
        let current = catalog.work_intake(record)?;
        catalog.change_work_intake(record, current, paused, epoch, None)
    })?;
    Ok(())
}

#[test]
fn paused_new_work_refuses_a_further_work_driver_binding() -> TestResult {
    let root = tempfile::tempdir()?;
    let owner = owner_fixture(root.path())?;
    RecordStore::new(&owner.remote.join("host")).next_epoch()?;
    let device = DeviceId::try_from_str(ORIGIN)?;
    let target = owner
        .authhub
        .block_on(Target::open(&owner.home, &device, Some(INSTANCE)))?;
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace)?;
    harw_home::trust::trust_project(&owner.home, &workspace)?;
    let launch =
        crate::personal_uia_capabilities::launch_fixture(&owner.home, &workspace, &target)?;
    let (bound, late) = (WorkId::new(), WorkId::new());
    launch(&bound, WorkDriverLaunchPhase::Prepare)?;

    pause_work(&target, true)?;
    launch(&bound, WorkDriverLaunchPhase::Launch)?;
    assert!(matches!(
        launch(&late, WorkDriverLaunchPhase::Prepare),
        Err(HostError::Denied(_))
    ));
    // The refused job has no link which could authorize a later start.
    assert!(launch(&late, WorkDriverLaunchPhase::Launch).is_err());

    pause_work(&target, false)?;
    launch(&late, WorkDriverLaunchPhase::Prepare)?;
    launch(&late, WorkDriverLaunchPhase::Launch)?;
    Ok(())
}

#[test]
fn prepared_work_outlives_a_model_change_and_a_pause_but_binds_nothing_new() -> TestResult {
    use harw_session_host::uia_catalog::LifecycleChange;

    let root = tempfile::tempdir()?;
    let owner = owner_fixture(root.path())?;
    let epoch = NonZeroU64::new(RecordStore::new(&owner.remote.join("host")).next_epoch()?)
        .ok_or("fixture epoch")?;
    let device = DeviceId::try_from_str(ORIGIN)?;
    let target = owner
        .authhub
        .block_on(Target::open(&owner.home, &device, Some(INSTANCE)))?;
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace)?;
    harw_home::trust::trust_project(&owner.home, &workspace)?;
    let launch =
        crate::personal_uia_capabilities::launch_fixture(&owner.home, &workspace, &target)?;
    let bound = WorkId::new();
    launch(&bound, WorkDriverLaunchPhase::Prepare)?;

    let catalog = PersonalUiaCatalog::open(&owner.remote.join(STORE).join("catalog"))?;
    let mut changed = owner.record.clone();
    changed.config_revision = changed.config_revision.checked_add(1).ok_or("revision")?;
    changed.model_route = Some(PersonalUiaModelRoute {
        provider: ProviderId::try_from_str(DEFAULT_PROVIDER)?,
        model: ModelId::try_from_str(DEFAULT_MODEL)?,
    });
    catalog.compare_and_set(Some(owner.record.config_revision), &changed)?;
    launch(&bound, WorkDriverLaunchPhase::Launch)?;
    assert!(launch(&WorkId::new(), WorkDriverLaunchPhase::Prepare).is_err());

    let paused = catalog.change_lifecycle(&changed, LifecycleChange::Pause, epoch, None)?;
    assert!(launch(&bound, WorkDriverLaunchPhase::Launch).is_err());
    catalog.change_lifecycle(&paused, LifecycleChange::Resume, epoch, None)?;
    launch(&bound, WorkDriverLaunchPhase::Launch)
        .map_err(|error| format!("after the resume: {error}"))?;
    Ok(())
}

#[test]
fn exact_owner_cycle_is_admitted_once_and_reattaches_after_epoch_restart() -> TestResult {
    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        profile,
        remote,
        authhub,
        personal_provider_file,
        registry,
        record,
    } = owner_fixture(root.path())?;
    let state = remote.join(STORE);
    let tenant = record.instance.scope.tenant.clone();
    let origin = registry.owner_provisioning_membership(&DeviceId::try_from_str(ORIGIN)?)?;
    let second = registry.owner_provisioning_membership(&DeviceId::try_from_str(OTHER_DEVICE)?)?;
    let records = RecordStore::new(&remote.join("host"));
    let offline_target = authhub
        .block_on(Target::open(&home, &origin.device, Some(INSTANCE)))
        .map_err(as_host_error)?;
    let offline_expiry = Timestamp::now().checked_add(SignedDuration::from_secs(3600))?;
    assert!(
        offline_target
            .apply_fixture_grant(
                offline_expiry,
                &[
                    AssistantCapability::Discover,
                    AssistantCapability::ObserveActivity,
                ]
            )
            .is_err()
    );
    let epoch =
        NonZeroU64::new(records.next_epoch()?).ok_or("first fixture epoch must be nonzero")?;
    let instance_ref = instance(&record, epoch);
    let now = Timestamp::now();
    let grants = PersonalUiaGrantStore::from_directory(
        open_private(&state.join("grants"))?,
        instance_ref.clone(),
        registry,
    )?;
    let expiry = now.checked_add(SignedDuration::from_secs(3600))?;
    for member in [&origin, &second] {
        let target = authhub
            .block_on(Target::open(&home, &member.device, Some(INSTANCE)))
            .map_err(as_host_error)?;
        target.apply_fixture_grant(
            expiry,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
                AssistantCapability::ObserveActivity,
            ],
        )?;
        let grant = grants
            .current_grant(&instance_ref, member)?
            .ok_or("fixture grant was not installed")?;
        assert!(
            grant
                .capabilities
                .contains(&AssistantCapability::ObserveActivity)
        );
    }
    let original_grant = grants
        .current_grant(&instance_ref, &origin)?
        .ok_or("missing original fixture grant")?
        .revision;
    let origin_target = authhub
        .block_on(Target::open(&home, &origin.device, Some(INSTANCE)))
        .map_err(as_host_error)?;
    origin_target.with_current_catalog(|_, _| {
        origin_target.with_current_work_grant(epoch, original_grant, expiry, || {
            let contention = open_private(&state.join("grants"))?;
            let lock = harw_fsutil::open_beneath(
                std::os::fd::AsFd::as_fd(&contention),
                Path::new(".uia-grants.lock"),
                OpenMode::read_write(),
            )?;
            assert!(lock.try_lock().is_err());
            Ok(())
        })
    })?;
    let mut source = write_completed_turn(&state, &record, instance_ref, &origin)?;
    let document = root.path().join("exported-chat-turn.json");
    let historical_source = source.encode_document()?;
    fs::write(&document, &historical_source)?;
    let document = document.to_str().ok_or("source path is not UTF-8")?;
    let workspace = root.path().join("project");
    fs::create_dir(&workspace)?;
    fs::write(workspace.join("README.md"), "# Fixture\n\n## Usage\n")?;
    harw_home::trust::trust_project(&home, &workspace)?;
    let spec_path = root.path().join("owner-cycle.json");
    let spec_file = spec_path.to_str().ok_or("spec path is not UTF-8")?;
    let mut spec = cycle_spec(&workspace, now, expiry)?;
    fs::write(&spec_path, serde_json::to_vec(&spec)?)?;
    let submit = ["submit", "--source", document, "--spec", spec_file];
    let jobs = Arc::new(JobStore::new(&profile));
    let triggers = TriggerAdmissionStore::new(&state);
    let key = trigger_key(&record, WorkId::try_from_str(TRIGGER)?)?;
    let preview = invoke(&home, ORIGIN, &submit)?;
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["model_route"]["provider"], PERSONAL_PROVIDER);
    assert_eq!(preview["model_route"]["model"], PERSONAL_MODEL);
    assert!(!preview.to_string().contains(PINNED_ENDPOINT));
    assert!(triggers.get(&key)?.is_none());
    assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
    let confirmation = preview["confirmation"]
        .as_str()
        .ok_or("missing preview confirmation")?;
    let work = preview["work_id"]
        .as_str()
        .ok_or("missing preview WorkId")?;
    let confirm = [
        "submit",
        "--source",
        document,
        "--spec",
        spec_file,
        "--confirm",
        confirmation,
    ];

    // Both devices have current grants for this exact instance. The other
    // device cannot use the original device's completed chat receipt.
    assert!(invoke(&home, OTHER_DEVICE, &confirm).is_err());
    let original = spec.clone();
    spec["cycle"]["acceptance"]["heading"]["must_contain"] = json!(["## Other scope"]);
    fs::write(&spec_path, serde_json::to_vec(&spec)?)?;
    assert!(
        invoke(&home, ORIGIN, &confirm)
            .unwrap_err()
            .contains(INVALID_CONFIRMATION)
    );
    assert!(triggers.get(&key)?.is_none());
    assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());

    // A replacement endpoint under the same model/provider ID requires fresh approval.
    fs::write(&spec_path, serde_json::to_vec(&original)?)?;
    write_provider(
        &personal_provider_file,
        PERSONAL_PROVIDER,
        REPLACEMENT_ENDPOINT,
    )?;
    let changed_route = invoke(&home, ORIGIN, &submit)?;
    assert_ne!(
        changed_route["destination_commitment"],
        preview["destination_commitment"]
    );
    assert!(
        invoke(&home, ORIGIN, &confirm)
            .unwrap_err()
            .contains(INVALID_CONFIRMATION)
    );
    assert!(triggers.get(&key)?.is_none());
    assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
    write_provider(&personal_provider_file, PERSONAL_PROVIDER, PINNED_ENDPOINT)?;

    spec = original.clone();
    spec["trigger_id"] = json!("expired-fixture-occurrence");
    spec["due_at"] = json!(now.checked_sub(SignedDuration::from_secs(120))?);
    spec["expires_at"] = json!(now.checked_sub(SignedDuration::from_secs(1))?);
    fs::write(&spec_path, serde_json::to_vec(&spec)?)?;
    let expired = invoke(&home, ORIGIN, &submit)?;
    let expired_token = expired["confirmation"]
        .as_str()
        .ok_or("missing expired preview confirmation")?;
    assert!(
        invoke(
            &home,
            ORIGIN,
            &[
                "submit",
                "--source",
                document,
                "--spec",
                spec_file,
                "--confirm",
                expired_token,
            ]
        )
        .unwrap_err()
        .contains("nicht mehr gültig")
    );
    let expired_key = trigger_key(&record, WorkId::try_from_str("expired-fixture-occurrence")?)?;
    assert!(triggers.get(&expired_key)?.is_none());
    assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());

    fs::write(&spec_path, serde_json::to_vec(&original)?)?;
    let first = invoke(&home, ORIGIN, &confirm)?;
    assert_eq!(first["state"], "admitted");
    assert_eq!(first["activity"]["work_id"], work);
    let work_id = WorkId::try_from_str(work)?;
    let stored = jobs.get(&work_id)?;
    assert_eq!(stored.scope.tenant(), &tenant);
    let repeated = invoke(&home, ORIGIN, &confirm)?;
    assert_eq!(first, repeated);
    assert_eq!(
        jobs.list(&JobListQuery::default())?.jobs,
        vec![stored.clone()]
    );

    let mut pending_spec = original.clone();
    pending_spec["trigger_id"] = json!(PENDING_TRIGGER);
    fs::write(&spec_path, serde_json::to_vec(&pending_spec)?)?;
    let pending_preview = invoke(&home, ORIGIN, &submit)?;
    let original_approval = pending_preview["review"]["request"]["approval"]["request"]
        .as_str()
        .ok_or("missing original approval reference")?;
    let pending_work = pending_preview["work_id"]
        .as_str()
        .ok_or("missing pending WorkId")?;
    let pending_id = WorkId::try_from_str(pending_work)?;
    let pending_args = [
        "recover-pending",
        "--trigger",
        PENDING_TRIGGER,
        "--work",
        pending_work,
        "--approval-id",
        original_approval,
        "--source",
        document,
    ];
    let target = authhub.block_on(Target::open(&home, &origin.device, Some(INSTANCE)))?;
    commit_outbox_before_job(
        &home,
        &target,
        &jobs,
        &source,
        pending_preview["review"].clone(),
    )?;
    assert!(matches!(
        jobs.get(&pending_id),
        Err(SessionStoreError::JobNotFound { .. })
    ));
    fs::write(&spec_path, serde_json::to_vec(&original)?)?;

    // Simulate reopening the coordinator on its durable epoch record. Each
    // CLI call already opens fresh membership, catalog and JobStore handles.
    let new_epoch = NonZeroU64::new(RecordStore::new(&remote.join("host")).next_epoch()?)
        .ok_or("restarted fixture epoch must be nonzero")?;
    assert!(new_epoch > epoch);
    assert!(invoke(&home, ORIGIN, &confirm).is_err());
    let pending = invoke(&home, ORIGIN, &pending_args)?;
    assert_eq!(pending["state"], "pending_admission");
    assert_eq!(pending["pending"]["work_id"], pending_work);
    assert_eq!(
        pending["pending"]["original_fence"]["owner_epoch"],
        epoch.get()
    );
    assert!(!pending.to_string().contains(OBJECTIVE));
    assert_eq!(invoke(&home, ORIGIN, &pending_args)?, pending);
    assert!(invoke(&home, OTHER_DEVICE, &pending_args).is_err());
    assert!(matches!(
        jobs.get(&pending_id),
        Err(SessionStoreError::JobNotFound { .. })
    ));
    let payload_path = ApprovalStore::new(&state)
        .root()
        .join(record.canonical_session.as_str())
        .join(original_approval)
        .with_extension("payload.json");
    let exact_payload = fs::read(&payload_path)?;
    let mut changed_payload: Value = serde_json::from_slice(&exact_payload)?;
    changed_payload["request"]["spec"]["objective"] = json!("changed work");
    fs::write(&payload_path, serde_json::to_vec(&changed_payload)?)?;
    assert!(invoke(&home, ORIGIN, &pending_args).is_err());
    fs::write(&payload_path, exact_payload)?;
    assert_eq!(invoke(&home, ORIGIN, &pending_args)?, pending);
    let other_instance = add_instance_with_grant(&remote, &record, &origin, new_epoch, expiry)?;
    assert!(invoke_for_instance(&home, ORIGIN, other_instance.as_str(), &pending_args).is_err());
    assert_eq!(invoke(&home, ORIGIN, &pending_args)?, pending);
    source.instance.coordinator.epoch = new_epoch;
    source.assistant_message = ItemId::try_from_str("different-message")?;
    fs::write(document, source.encode_document()?)?;
    assert!(invoke(&home, ORIGIN, &submit).is_err());
    let recovered = invoke(
        &home,
        ORIGIN,
        &["recover", "--trigger", TRIGGER, "--work", work],
    )?;
    assert_eq!(recovered["status"]["state"], "ready");
    assert!(recovered["result"].is_null());
    assert!(!recovered.to_string().contains(OBJECTIVE));
    let exported = invoke(
        &home,
        ORIGIN,
        &["export", "--trigger", TRIGGER, "--work", work],
    )?;
    assert_eq!(exported, recovered["activity"]);
    let reattach: AssistantJobStatusRequest = serde_json::from_value(exported)?;
    reattach.validate()?;
    assert!(reattach.instance == instance(&record, new_epoch));
    assert_eq!(reattach.work_id.as_str(), work);
    assert_eq!(jobs.list(&JobListQuery::default())?.jobs, vec![stored]);

    // Exercise the actual worker's exact execution admission without running
    // a worker process or sending any request to either configured model.
    let claim = jobs.claim(
        &work_id,
        &ClaimRequest {
            worker_id: crate::job_worker::PERSONAL_CYCLE_WORKER_ID.into(),
            lease_ttl: SignedDuration::from_secs(300),
            now: Timestamp::now(),
        },
    )?;
    let execution = authhub.block_on(execution::Execution::open(
        &home,
        &workspace,
        Arc::clone(&jobs),
        &claim,
    ))?;
    assert_eq!(execution.model_id().as_str(), PERSONAL_MODEL);
    execution.verify()?;
    let mut admitted = None;
    execution.with_driver_authority(Box::new(|| {
        admitted = Some(
            execution
                .hold(&claim.token)
                .and_then(|held| held.still_live()),
        );
    }))?;
    admitted.ok_or("missing driver operation")??;
    let mut stale_token = claim.token.clone();
    stale_token.nonce.push('x');
    assert!(execution.hold(&stale_token).is_err());
    let mut wrong_holder = claim.clone();
    wrong_holder.lease.holder = "other-worker".into();
    let mut wrong_scope = claim.clone();
    wrong_scope.scope = harw_job_runtime::JobScope::new(
        TenantId::try_from_str("cycle-fixture-other-tenant")?,
        claim.scope.workspace().clone(),
        claim.scope.submitter().clone(),
    );
    for foreign_claim in [wrong_holder, wrong_scope] {
        assert!(matches!(
            authhub.block_on(execution::Execution::open(
                &home,
                &workspace,
                Arc::clone(&jobs),
                &foreign_claim
            )),
            Err(HostError::Revoked)
        ));
    }

    let running = jobs.get(&work_id)?;
    write_provider(
        &personal_provider_file,
        PERSONAL_PROVIDER,
        REPLACEMENT_ENDPOINT,
    )?;
    assert!(matches!(execution.verify(), Err(HostError::Revoked)));
    let mut stale_step = false;
    assert!(
        execution
            .with_driver_authority(Box::new(|| stale_step = true))
            .is_err()
    );
    assert!(!stale_step);
    assert!(matches!(
        authhub.block_on(execution::Execution::open(
            &home,
            &workspace,
            Arc::clone(&jobs),
            &claim
        )),
        Err(HostError::Revoked)
    ));
    assert_eq!(jobs.get(&work_id)?, running);
    write_provider(&personal_provider_file, PERSONAL_PROVIDER, PINNED_ENDPOINT)?;
    let execution = Arc::new(execution);
    authhub.block_on(execution.verify_after_run())?;
    let success = execution::SuccessGuard::default();
    let mut admitted = 0;
    success.with_current(&claim.token, Box::new(|_| admitted += 1));
    assert_eq!(admitted, 0, "an unbound runner cannot publish");
    assert!(success.bind(&execution));
    success.with_current(&stale_token, Box::new(|_| admitted += 1));
    assert_eq!(admitted, 0, "the exact verified lease is required");
    success.with_current(&claim.token, Box::new(|_| admitted += 1));
    assert_eq!(admitted, 1);
    // A successful verification renews the lease and increments the job revision.
    let renewed = jobs.get(&work_id)?;
    assert!(renewed.revision > running.revision);
    grants.revoke(&origin.device, original_grant)?;
    success.with_current(&claim.token, Box::new(|_| admitted += 1));
    assert_eq!(
        admitted, 1,
        "revocation after verification refuses publication"
    );
    assert!(
        execution
            .with_driver_authority(Box::new(|| stale_step = true))
            .is_err()
    );
    assert!(!stale_step);
    fs::write(document, historical_source)?;
    assert!(invoke(&home, ORIGIN, &pending_args).is_err());
    assert!(matches!(
        jobs.get(&pending_id),
        Err(SessionStoreError::JobNotFound { .. })
    ));
    assert!(matches!(execution.verify(), Err(HostError::Revoked)));
    assert!(
        authhub
            .block_on(execution::Execution::open(
                &home,
                &workspace,
                Arc::clone(&jobs),
                &claim
            ))
            .is_err()
    );
    assert_eq!(jobs.list(&JobListQuery::default())?.jobs, vec![renewed]);
    Ok(())
}

#[cfg(feature = "onion-internal-probe")]
#[test]
fn workbench_requires_the_exact_delegated_peer_owner_for_receipts() -> TestResult {
    use crate::{personal_uia_capabilities::activity::workbench, personal_uia_team::peer};
    use AssistantCapability::{
        DelegateTasks, Discover, ObserveActivity, ReadConversation, SendMessage,
    };

    let root = tempfile::tempdir()?;
    let owner = owner_fixture(root.path())?;
    let registry = DeviceRegistry::new(&owner.remote);
    let mut devices = registry.records()?;
    let policy = owner
        .remote
        .join(harw_node_listener::identity::REGISTRY_FILE);
    let original = fs::read(&policy)?;
    for row in &mut devices {
        row.approve_optin = true;
    }
    let text = devices
        .iter()
        .map(DeviceRecord::render)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&policy, format!("{text}\n"))?;
    let host = RecordStore::new(&owner.remote.join("host"));
    let epoch = NonZeroU64::new(host.next_epoch()?).ok_or("epoch")?;
    let expiry = Timestamp::now().checked_add(SignedDuration::from_secs(3600))?;
    let delegate = |device: &str| -> TestResult<_> {
        let target = owner.authhub.block_on(Target::open(
            &owner.home,
            &DeviceId::try_from_str(device)?,
            Some(INSTANCE),
        ))?;
        let revision = target.apply_fixture_grant(
            expiry,
            &[
                Discover,
                ReadConversation,
                SendMessage,
                ObserveActivity,
                DelegateTasks,
            ],
        )?;
        Ok((target, revision))
    };
    let (target, revision) = delegate(ORIGIN)?;
    delegate(OTHER_DEVICE)?;
    let recipient = instance(&owner.record, epoch);
    let job = peer::recipient_receipt_fixture(&owner.home, &target, recipient.clone(), revision)?;
    let ids = [job.job.id.to_string()];
    let global = crate::cli::GlobalArgs {
        home: Some(owner.home.clone()),
        ..Default::default()
    };
    let inspect =
        |device, ids: &[String]| workbench::snapshot(&global, device, INSTANCE, ids, root.path());
    let expected = json!({"version": 1, "activities": [
        {"kind": "peer_recipient_receipt", "state": "completed", "revision": job.revision,
         "updated_at": job.job.updated_at}
    ]});
    assert_eq!(inspect(ORIGIN, &ids)?, expected);
    assert!(inspect(OTHER_DEVICE, &ids).is_err());
    let missing = format!("idem-{}", ContentDigest::of(b"unknown"));
    assert!(inspect(ORIGIN, &[job.job.id.to_string(), missing]).is_err());
    fs::write(&policy, original)?;
    assert!(inspect(ORIGIN, &ids).is_err());
    fs::write(&policy, format!("{text}\n"))?;
    assert_eq!(inspect(ORIGIN, &ids)?, expected);
    let grants = PersonalUiaGrantStore::from_directory(
        open_private(&target.instance_dir().join("grants"))?,
        recipient,
        owner.registry,
    )?;
    grants.grant(
        target.member(),
        Some(revision),
        expiry,
        &[Discover, ObserveActivity],
    )?;
    assert!(inspect(ORIGIN, &ids).is_err());
    Ok(())
}

#[test]
fn workbench_reads_known_jobs_after_restart_only_under_exact_observation_grant() -> TestResult {
    use crate::personal_uia_capabilities::activity::{complete_fixture, workbench};
    use harw_protocol::uia::AssistantCapability::{
        Discover, ObserveActivity, ReadConversation, SendMessage,
    };

    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        profile,
        remote,
        authhub,
        registry,
        record,
        ..
    } = owner_fixture(root.path())?;
    let state = remote.join(STORE);
    let host = RecordStore::new(&remote.join("host"));
    let epoch = NonZeroU64::new(host.next_epoch()?).ok_or("missing fixture epoch")?;
    let origin = registry.owner_provisioning_membership(&DeviceId::try_from_str(ORIGIN)?)?;
    let second = registry.owner_provisioning_membership(&DeviceId::try_from_str(OTHER_DEVICE)?)?;
    let target = authhub.block_on(Target::open(&home, &origin.device, Some(INSTANCE)))?;
    let now = Timestamp::now();
    let expiry = now.checked_add(SignedDuration::from_secs(3600))?;
    let send = target.apply_fixture_grant(expiry, &[Discover, ReadConversation, SendMessage])?;
    let selector = instance(&record, epoch);
    let grants = PersonalUiaGrantStore::from_directory(
        open_private(&state.join("grants"))?,
        selector.clone(),
        registry.clone(),
    )?;
    let workspace = root.path().join("project");
    fs::create_dir(&workspace)?;
    fs::write(workspace.join("README.md"), "# Fixture\n\n## Usage\n")?;
    harw_home::trust::trust_project(&home, &workspace)?;
    let source = write_completed_turn(&state, &record, selector, &origin)?;
    let document = root.path().join("turn.json");
    let spec = root.path().join("cycle.json");
    fs::write(&document, source.encode_document()?)?;
    fs::write(
        &spec,
        serde_json::to_vec(&cycle_spec(&workspace, now, expiry)?)?,
    )?;
    let mut submit = vec![
        "submit",
        "--source",
        document.to_str().ok_or("source")?,
        "--spec",
        spec.to_str().ok_or("spec")?,
    ];
    let review = invoke(&home, ORIGIN, &submit)?;
    submit.extend([
        "--confirm",
        review["confirmation"].as_str().ok_or("preview")?,
    ]);
    let admission = invoke(&home, ORIGIN, &submit)?;
    let cycle = WorkId::try_from_str(admission["activity"]["work_id"].as_str().ok_or("job")?)?;
    let driver = complete_fixture(&home, &workspace, &target)?;
    let jobs = JobStore::new(&profile);
    let ready = jobs.get(&cycle)?;
    let completed = jobs.get(&driver)?;
    let ids = [driver.as_str().to_owned(), cycle.as_str().to_owned()];
    let global = crate::cli::GlobalArgs {
        home: Some(home.clone()),
        json: true,
        ..Default::default()
    };
    let inspect = |device: &str, id: &str, work: &[String], cwd: &Path| {
        workbench::snapshot(&global, device, id, work, cwd)
    };
    assert!(inspect(ORIGIN, INSTANCE, &ids, &workspace).is_err());
    let observe = grants.grant(&origin, Some(send), expiry, &[Discover, ObserveActivity])?;
    grants.grant(&second, None, expiry, &[Discover, ObserveActivity])?;
    // The same device can observe a second, separately pinned personal UIA.
    let other = add_instance_with_grant(&remote, &record, &origin, epoch, expiry)?;
    let alternate = authhub.block_on(Target::open(&home, &origin.device, Some(other.as_str())))?;
    let alternate_grants = PersonalUiaGrantStore::from_directory(
        open_private(&alternate.instance_dir().join("grants"))?,
        instance(alternate.record(), epoch),
        registry,
    )?;
    alternate_grants.grant(
        &origin,
        Some(NonZeroU64::MIN),
        expiry,
        &[Discover, ObserveActivity],
    )?;
    let expected = json!({"version": 1, "activities": [
        {"kind": "work_driver", "state": "completed", "revision": completed.revision,
         "updated_at": completed.job.updated_at},
        {"kind": "intent_cycle", "state": "ready", "revision": ready.revision,
         "updated_at": ready.job.updated_at},
    ]});
    assert_eq!(inspect(ORIGIN, INSTANCE, &ids, &workspace)?, expected);
    assert!(host.next_epoch()? > epoch.get());
    assert_eq!(inspect(ORIGIN, INSTANCE, &ids, &workspace)?, expected);
    for one in &ids {
        let single = std::slice::from_ref(one);
        assert!(inspect(OTHER_DEVICE, INSTANCE, single, &workspace).is_err());
        assert!(inspect(ORIGIN, other.as_str(), single, &workspace).is_err());
        assert!(inspect(ORIGIN, INSTANCE, single, root.path()).is_err());
    }
    let missing = format!("trigger-{}", ContentDigest::of(b"unadmitted"));
    let mixed = [driver.as_str().to_owned(), missing.clone()];
    let error = inspect(ORIGIN, INSTANCE, &mixed, &workspace);
    assert!(error.is_err_and(|e| !e.contains(&missing) && !e.contains(driver.as_str())));
    grants.revoke(&origin.device, observe)?;
    assert!(inspect(ORIGIN, INSTANCE, &ids, &workspace).is_err());
    assert_eq!(jobs.get(&cycle)?, ready);
    assert_eq!(jobs.get(&driver)?, completed);
    Ok(())
}

pub(super) fn cycle_spec(workspace: &Path, now: Timestamp, expiry: Timestamp) -> TestResult<Value> {
    Ok(json!({
        "trigger_id": TRIGGER,
        "workspace": workspace,
        "due_at": now.checked_sub(SignedDuration::from_secs(60))?,
        "expires_at": expiry,
        "token_budget": 2048,
        "cycle": {
            "schema_version": 1,
            "objective": OBJECTIVE,
            "read_targets": {"readme": "README.md"},
            "acceptance": {"heading": {"target": "readme", "must_contain": ["## Usage"]}},
            "limits": {
                "max_transitions": 8,
                "max_chain_depth": 0,
                "max_spawn_depth": 0,
                "max_parallel_segments": 1,
                "max_stall_transitions": 2,
            },
        },
    }))
}

// Reach the real HTTP dispatch admission, then unconditionally stop there.
// The nested check runs only if the worker's outer check permitted dispatch.
fn dispatch_allowed(runtime: &tokio::runtime::Runtime, worker: &Arc<execution::Execution>) -> bool {
    use harw_provider_http::ExactRequestAdmission;
    use std::sync::atomic::{AtomicBool, Ordering};

    let reached = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&reached);
    let request = harw_core::ModelRequest::new(
        harw_extension_api::LoadedInstructions::default(),
        Vec::new(),
        harw_core::ConversationHistory::new(),
        Vec::new(),
    );
    let provider = worker.model();
    let result = runtime.block_on(worker.during(ExactRequestAdmission::with_scope(
        move || {
            observed.store(true, Ordering::SeqCst);
            false
        },
        provider.respond(request),
    )));
    assert!(matches!(result, Err(ref error) if ExactRequestAdmission::is_denied(error)));
    reached.load(Ordering::SeqCst)
}

#[test]
fn followed_cycle_rechecks_profile_and_signer_before_dispatch_and_publication() -> TestResult {
    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        profile,
        remote,
        authhub,
        registry,
        record,
        ..
    } = owner_fixture(root.path())?;
    // One device opts in. A second member of the same owner submits the job.
    const ALTERNATE_MODEL: &str = "cycle-alternate-same-provider";
    fs::write(
        profile
            .join("models")
            .join(format!("{ALTERNATE_MODEL}.toml")),
        format!(
            "id = {ALTERNATE_MODEL:?}\nprovider = {DEFAULT_PROVIDER:?}\ncontext_window = 32768\n"
        ),
    )?;
    let (_, review) = profile_model::invoke_model(&home, &["--follow-profile"])?;
    let token = review["confirmation"].as_str().ok_or("profile review")?;
    profile_model::invoke_model(&home, &["--follow-profile", "--confirm", token])?;
    let state = remote.join(STORE);
    let record = PersonalUiaCatalog::open(&state.join("catalog"))?
        .read(&record.instance)?
        .ok_or("followed catalog record")?;
    let policy = record.profile_policy.as_ref().ok_or("missing policy")?;
    assert_eq!(policy.owner_device.as_str(), ORIGIN);
    let config_file = profile.join("config.toml");
    let defaults = fs::read_to_string(&config_file)?;
    let change_profile = || {
        fs::write(
            &config_file,
            format!(
                "{defaults}uia_provider = {DEFAULT_PROVIDER:?}\nuia_model = {ALTERNATE_MODEL:?}\n"
            ),
        )
    };
    let restore_profile = || fs::write(&config_file, &defaults);
    let epoch = NonZeroU64::new(RecordStore::new(&remote.join("host")).next_epoch()?)
        .ok_or("fixture epoch")?;
    let sender = registry.owner_provisioning_membership(&DeviceId::try_from_str(OTHER_DEVICE)?)?;
    let target = authhub.block_on(Target::open(&home, &sender.device, Some(INSTANCE)))?;
    let now = Timestamp::now();
    let expiry = now.checked_add(SignedDuration::from_secs(3600))?;
    target.apply_fixture_grant(
        expiry,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
            AssistantCapability::ObserveActivity,
        ],
    )?;
    let turn = write_completed_turn(&state, &record, instance(&record, epoch), &sender)?;
    let document = root.path().join("turn.json");
    fs::write(&document, turn.encode_document()?)?;
    let workspace = root.path().join("project");
    fs::create_dir(&workspace)?;
    fs::write(workspace.join("README.md"), "# Fixture\n\n## Usage\n")?;
    harw_home::trust::trust_project(&home, &workspace)?;
    let spec = root.path().join("cycle.json");
    fs::write(
        &spec,
        serde_json::to_vec(&cycle_spec(&workspace, now, expiry)?)?,
    )?;
    let submit = [
        "submit",
        "--source",
        document.to_str().ok_or("fixture source")?,
        "--spec",
        spec.to_str().ok_or("fixture spec")?,
    ];
    let preview = invoke(&home, OTHER_DEVICE, &submit)?;
    assert_eq!(preview["model_route"]["model"], DEFAULT_MODEL);
    let token = preview["confirmation"].as_str().ok_or("cycle review")?;
    let confirm = [&submit[..], &["--confirm", token]].concat();
    let jobs = Arc::new(JobStore::new(&profile));
    change_profile()?;
    // Even a selection allowed by the same provider pin cannot precede
    // the gateway's catalog update or replace an existing work approval.
    let config = harw_config::discover_config(&[home.clone(), profile.clone()])?;
    let selected = crate::personal_uia_model::followed_selection(&config, policy)?;
    assert_eq!(selected.route.model.as_str(), ALTERNATE_MODEL);
    assert!(invoke(&home, OTHER_DEVICE, &submit).is_err());
    assert!(invoke(&home, OTHER_DEVICE, &confirm).is_err());
    assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
    restore_profile()?;
    let provider = profile
        .join("providers")
        .join(format!("{DEFAULT_PROVIDER}.toml"));
    let original = fs::read(&provider)?;
    write_provider(&provider, DEFAULT_PROVIDER, REPLACEMENT_ENDPOINT)?;
    assert!(invoke(&home, OTHER_DEVICE, &submit).is_err());
    fs::write(&provider, original)?;
    let admitted = invoke(&home, OTHER_DEVICE, &confirm)?;
    let work = WorkId::try_from_str(admitted["activity"]["work_id"].as_str().ok_or("work")?)?;
    let prepared = execution::Prepared::read(&jobs, &work)?;
    let ready = jobs.get(&work)?;
    change_profile()?;
    let mut ran = false;
    assert!(matches!(
        prepared.with_current(&home, &workspace, &jobs, &target, &ready, || {
            ran = true;
            Ok(())
        }),
        Err(HostError::Revoked)
    ));
    assert!(!ran);
    restore_profile()?;
    let claim = jobs.claim(
        &work,
        &ClaimRequest {
            worker_id: crate::job_worker::PERSONAL_CYCLE_WORKER_ID.into(),
            lease_ttl: SignedDuration::from_secs(300),
            now: Timestamp::now(),
        },
    )?;
    let open = || {
        authhub.block_on(execution::Execution::open(
            &home,
            &workspace,
            Arc::clone(&jobs),
            &claim,
        ))
    };
    let worker = Arc::new(open()?);
    let success = execution::SuccessGuard::default();
    assert!(success.bind(&worker));
    let publishes = || {
        let mut published = false;
        success.with_current(&claim.token, Box::new(|_| published = true));
        published
    };
    assert!(dispatch_allowed(&authhub, &worker));
    assert!(publishes());

    // The old provider and model remain installed. Selection alone changes.
    change_profile()?;
    assert!(matches!(open(), Err(HostError::Revoked)));
    assert!(!dispatch_allowed(&authhub, &worker));
    assert!(authhub.block_on(worker.verify_after_run()).is_err());
    assert!(!publishes());
    restore_profile()?;
    assert!(dispatch_allowed(&authhub, &worker));
    assert!(publishes());

    // Revoking only the policy signer must also stop the second device's
    // worker while its own enrollment, grant, job and catalog remain intact.
    revoke_profile_signer(&remote)?;
    target.with_current_catalog(|_, _| target.current_send_grant().map(drop))?;
    assert!(matches!(open(), Err(HostError::Revoked)));
    assert!(!dispatch_allowed(&authhub, &worker));
    assert!(!publishes());
    Ok(())
}

fn revoke_profile_signer(remote: &Path) -> TestResult {
    let membership = remote.join("user-device-membership-v1.json");
    let mut roster: Value = serde_json::from_slice(&fs::read(&membership)?)?;
    roster["revision"] = json!(3);
    let signer = roster["bindings"]
        .as_array_mut()
        .ok_or("roster")?
        .iter_mut()
        .find(|row| row["device"]["device"] == ORIGIN)
        .ok_or("policy signer")?;
    signer["revoked_revision"] = json!(3);
    fs::write(&membership, serde_json::to_vec(&roster)?)?;
    Ok(())
}

#[test]
fn followed_workdriver_rechecks_the_effective_endpoint_role_and_signer() -> TestResult {
    use crate::personal_uia_capabilities::{build_detached_provider, goal_fixture};
    use crate::runtime_entry::{local_principal, runtime_spec};
    use harw_provider_http::ExactRequestAdmission;

    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        profile,
        remote,
        authhub,
        record,
        ..
    } = owner_fixture(root.path())?;
    // Own the loopback address even if a regression permits a request.
    let sink = std::net::TcpListener::bind("127.0.0.1:0")?;
    sink.set_nonblocking(true)?;
    let endpoint = format!("http://{}/v1", sink.local_addr()?);
    let provider_file = profile
        .join("providers")
        .join(format!("{DEFAULT_PROVIDER}.toml"));
    write_provider(&provider_file, DEFAULT_PROVIDER, &endpoint)?;
    let config_file = profile.join("config.toml");
    let defaults = format!(
        "{}\n[tools.plan]\nenabled = true\npersist = true\n",
        fs::read_to_string(&config_file)?
    );
    fs::write(&config_file, &defaults)?;
    let args = [
        "--follow-profile",
        "--allow-profile-provider",
        PERSONAL_PROVIDER,
    ];
    let (_, review) = profile_model::invoke_model(&home, &args)?;
    let token = review["confirmation"].as_str().ok_or("profile review")?;
    profile_model::invoke_model(&home, &[&args[..], &["--confirm", token]].concat())?;
    let record = PersonalUiaCatalog::open(&remote.join(STORE).join("catalog"))?
        .read(&record.instance)?
        .ok_or("followed catalog record")?;
    let sender = DeviceId::try_from_str(OTHER_DEVICE)?;
    let target = authhub.block_on(Target::open(&home, &sender, Some(INSTANCE)))?;
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace)?;
    let workspace = workspace.canonicalize()?;
    fs::write(workspace.join("Cargo.toml"), "[workspace]\n")?;
    fs::write(workspace.join("proof.txt"), "verified fixture artifact\n")?;
    let spec = runtime_spec(
        harw_runtime::EntryKind::Tui,
        &home,
        &workspace,
        local_principal(IngressSurface::Tui),
    );
    // A project trusted for work cannot replace the gateway destination
    // under the very same provider and model IDs before a new admission.
    let overlay = workspace
        .join(harw_home::project_dir_name())
        .join("providers");
    fs::create_dir_all(&overlay)?;
    let override_file = overlay.join(format!("{DEFAULT_PROVIDER}.toml"));
    write_provider(&override_file, DEFAULT_PROVIDER, REPLACEMENT_ENDPOINT)?;
    harw_home::trust::trust_project(&home, &workspace)?;
    let (overlaid, _) = harw_runtime::load_config(&spec)?;
    assert_eq!(
        overlaid
            .providers
            .get(DEFAULT_PROVIDER)
            .ok_or("project provider")?
            .base_url,
        REPLACEMENT_ENDPOINT
    );
    assert!(matches!(
        goal_fixture::admit(&authhub, &home, &workspace, &sender, &record),
        Err(error) if error.to_string().contains("profile authorization")
    ));
    let jobs = JobStore::new(&profile);
    assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
    fs::remove_file(&override_file)?;
    harw_home::trust::trust_project(&home, &workspace)?;
    let admitted = goal_fixture::admit(&authhub, &home, &workspace, &sender, &record)?;
    let work = &admitted.work;
    let eligible = || (admitted.filter)(&jobs, work);
    let bytes = crate::chat_work_driver::personal_activity_route(&jobs, &workspace, work)
        .ok_or("personal launch")?;
    let (config, _) = harw_runtime::load_config(&spec)?;
    let reopen = || build_detached_provider(&home, &workspace, work, &config, &bytes);
    assert!(build_detached_provider(&home, &workspace, work, &overlaid, &bytes).is_err());
    let provider = reopen()?;
    assert!(eligible());

    let denied = |switch: Option<(PathBuf, String)>| -> TestResult {
        let request = harw_core::ModelRequest::new(
            harw_extension_api::LoadedInstructions::default(),
            Vec::new(),
            harw_core::ConversationHistory::new(),
            Vec::new(),
        );
        // The outer scope runs after provider pacing, immediately before
        // the mounted worker rechecks its own admission at HTTP dispatch.
        let response = authhub.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                ExactRequestAdmission::with_scope(
                    move || {
                        switch
                            .as_ref()
                            .is_none_or(|(path, text)| fs::write(path, text).is_ok())
                    },
                    provider.respond(request),
                ),
            )
            .await
        })?;
        assert!(matches!(response, Err(ref error) if ExactRequestAdmission::is_denied(error)));
        assert!(
            matches!(sink.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        Ok(())
    };
    let changed =
        format!("uia_provider = {PERSONAL_PROVIDER:?}\nuia_model = {PERSONAL_MODEL:?}\n{defaults}");
    // Another followed model leaves admitted work on its own route.
    fs::write(&config_file, &changed)?;
    assert!(eligible() && reopen().is_ok());
    fs::write(&config_file, &defaults)?;
    // A moved destination stops it, also directly before the dispatch.
    let moved = fs::read_to_string(&provider_file)?.replace(&endpoint, REPLACEMENT_ENDPOINT);
    denied(Some((provider_file.clone(), moved.clone())))?;
    assert_eq!(fs::read_to_string(&provider_file)?, moved);
    assert!(!eligible() && reopen().is_err());
    write_provider(&provider_file, DEFAULT_PROVIDER, &endpoint)?;
    assert!(eligible() && reopen().is_ok());

    fs::write(harw_home::active_profile_path(&home), "other-profile")?;
    denied(None)?;
    assert!(!eligible());
    fs::write(harw_home::active_profile_path(&home), target.profile_name())?;
    assert!(eligible());
    revoke_profile_signer(&remote)?;
    target.with_current_catalog(|_, _| Ok(()))?;
    denied(None)?;
    assert!(!eligible() && reopen().is_err());
    Ok(())
}

pub(super) fn commit_outbox_before_job(
    home: &Path,
    target: &Target,
    jobs: &JobStore,
    source: &AssistantOwnerWorkReference,
    payload: Value,
) -> TestResult<(
    harw_session_store::TriggerSchedule,
    harw_session_store::TriggerOccurrence,
    harw_job_runtime::StoredJob,
)> {
    let request: TriggerCycleRequest = serde_json::from_value(payload["request"].clone())?;
    let workspace_path = payload["canonical_root"]
        .as_str()
        .ok_or("missing approved workspace")?;
    let owner = local_owner();
    let committed = target.with_current_catalog(|catalog, record| {
        let directory = target.instance_dir();
        let receipt = read_persistent_uia_completed_receipt(
            catalog,
            record,
            &TranscriptStore::new(&directory.join("transcripts")),
            target.member(),
            PersonalUiaReceiptRequest {
                client_request_id: &source.client_request_id,
                user_message: &source.user_message,
                assistant_message: &source.assistant_message,
                text_digest: source.text_digest,
            },
        )?;
        let workspace = resolve_workspace(home, &request.key.tenant, Path::new(workspace_path))?;
        let trust =
            harw_home::trust::project_digest(workspace.canonical_root()).map_err(as_host_error)?;
        let metadata = workspace.canonical_root().metadata()?;
        let binding = execution::Binding::prepare(
            home,
            target,
            record,
            source.instance.coordinator.epoch,
            receipt.witness_digest(),
            trust,
            (metadata.dev(), metadata.ino()),
            None,
        )?;
        assert_eq!(binding.source()?, request.source);
        let review =
            TriggerCycleReview::prepare(request, &workspace, &owner).map_err(as_host_error)?;
        assert_eq!(review.approval_payload(), &payload);
        let schedule = review.schedule();
        let work = schedule.occurrence_id().ok_or(HostError::NotFound)?;
        let now = Timestamp::now();
        let input = IntentCycleJobInput {
            schema_version: harw_plan_bridge::cycle_job::INTENT_CYCLE_INPUT_SCHEMA_VERSION,
            cycle_id: work.to_string(),
            intent_id: format!("intent-{work}"),
            spec: review.request().spec.clone(),
            requested_by: owner.id().to_owned(),
            tenant: Some(schedule.key.tenant.clone()),
            workspace_root: Some(workspace.canonical_root().to_path_buf()),
            learning_root: None,
            personal_execution: Some(schedule.source),
        };
        let job = harw_plan_bridge::cycle_job::build_ready_cycle_job(
            &workspace,
            work.clone(),
            &input,
            Some(review.request().token_budget.get()),
            now,
            review.request().due_at,
        )
        .map_err(as_host_error)?;
        approve_once(&ApprovalStore::new(&directory), &review, now)?;
        binding.persist(jobs, schedule, &work)?;
        let triggers = TriggerAdmissionStore::new(&directory);
        triggers.create_or_verify(schedule).map_err(as_host_error)?;
        let occurrence = triggers
            .commit_due(schedule, &job, now)
            .map_err(as_host_error)?;
        Ok((schedule.clone(), occurrence, job))
    })?;
    Ok(committed)
}

const RESULT_FACT: &str = "completed-work";

fn review_result(
    home: &Path,
    cwd: &Path,
    device: &str,
    work: &WorkId,
    trigger: Option<&str>,
    until: Timestamp,
    token: Option<&str>,
) -> Result<Value, String> {
    let deadline = until.to_string();
    let mut args = Vec::new();
    if let Some(trigger) = trigger {
        args.extend(["grant-result", "--trigger", trigger]);
    } else {
        args.push("grant-work-result");
    }
    args.extend([
        "--work",
        work.as_str(),
        "--fact",
        RESULT_FACT,
        "--expires-at",
        deadline.as_str(),
        "--allow-canonical-readership",
    ]);
    result_command(home, cwd, device, INSTANCE, &args, token, &[])
}

fn result_command(
    home: &Path,
    cwd: &Path,
    device: &str,
    slot: &str,
    action: &[&str],
    token: Option<&str>,
    input: &[u8],
) -> Result<Value, String> {
    let mut args = vec![
        "harw",
        "--home",
        home.to_str().ok_or("fixture home is not UTF-8")?,
        "uia",
        "memory",
        "--device",
        device,
        "--instance",
        slot,
    ];
    args.extend_from_slice(action);
    if let Some(token) = token {
        args.extend(["--confirm", token]);
    }
    let cli = Cli::try_parse_from(args).map_err(|error| error.to_string())?;
    let Some(Command::Uia {
        action: UiaAction::Memory(args),
    }) = cli.command
    else {
        return Err("expected Personal UIA memory command".into());
    };
    crate::personal_uia_memory::memory_command_fixture(&cli.global, args, cwd, input)
}

fn enable_profile_follow(home: &Path) -> TestResult {
    let (_, review) = profile_model::invoke_model(home, &["--follow-profile"])?;
    let token = review["confirmation"].as_str().ok_or("profile review")?;
    profile_model::invoke_model(home, &["--follow-profile", "--confirm", token])?;
    Ok(())
}

#[test]
fn followed_work_result_rechecks_destination_and_signer_before_disclosure() -> TestResult {
    use crate::personal_uia_capabilities::activity::complete_fixture;
    use crate::personal_uia_memory::RecallDirectory;

    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        profile,
        remote,
        authhub,
        ..
    } = owner_fixture(root.path())?;
    enable_profile_follow(&home)?;
    RecordStore::new(&remote.join("host")).next_epoch()?;
    // The device reviewing the result is distinct from the profile signer.
    let sender = DeviceId::try_from_str(OTHER_DEVICE)?;
    let owner = authhub.block_on(Target::open(&home, &sender, Some(INSTANCE)))?;
    let expiry = Timestamp::now().checked_add(SignedDuration::from_secs(1800))?;
    owner.apply_fixture_grant(
        expiry,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ],
    )?;
    let workspace = root.path().join("project");
    fs::create_dir(&workspace)?;
    harw_home::trust::trust_project(&home, &workspace)?;
    let work = complete_fixture(&home, &workspace, &owner)?;
    let completed = JobStore::new(&profile).get(&work)?;
    let directory = owner.instance_dir();
    let disclosures = RecallDirectory::new(directory.clone(), Arc::new(open_private(&directory)?));
    let invoke = |token: Option<&str>| {
        review_result(&home, &workspace, OTHER_DEVICE, &work, None, expiry, token)
    };
    let preview = invoke(None)?;
    let token = preview["confirmation"].as_str().ok_or("result review")?;
    let provider = profile
        .join("providers")
        .join(format!("{DEFAULT_PROVIDER}.toml"));
    let original = fs::read(&provider)?;
    write_provider(&provider, DEFAULT_PROVIDER, REPLACEMENT_ENDPOINT)?;
    assert!(invoke(None).is_err());
    assert!(invoke(Some(token)).is_err());
    fs::write(&provider, original)?;
    assert!(invoke(None)?["confirmation"] == token);
    revoke_profile_signer(&remote)?;
    owner.with_current_catalog(|_, _| owner.current_send_grant().map(drop))?;
    assert!(invoke(None).is_err());
    assert!(invoke(Some(token)).is_err());
    assert!(matches!(
        disclosures.with_current_disclosure(&sender, RESULT_FACT, |_| Ok(())),
        Err(HostError::NotFound)
    ));
    assert_eq!(JobStore::new(&profile).get(&work)?, completed);
    Ok(())
}

// The offline detached fixture supplies the real completed checkpoint and
// the post-restart owner epoch. Only the return to chat follows the profile.
pub(super) fn check_followed_cycle_result(
    home: &Path,
    profile: &Path,
    workspace: &Path,
    trigger: &str,
    work: &WorkId,
    expiry: Timestamp,
) -> TestResult {
    const OTHER_MODEL: &str = "result-other-model";
    let profile_file = profile.join("config.toml");
    let defaults =
        format!("default_provider = {PERSONAL_PROVIDER:?}\ndefault_model = {PERSONAL_MODEL:?}\n");
    fs::write(&profile_file, &defaults)?;
    fs::write(
        profile.join("models").join(format!("{OTHER_MODEL}.toml")),
        format!("id = {OTHER_MODEL:?}\nprovider = {PERSONAL_PROVIDER:?}\ncontext_window = 32768\n"),
    )?;
    enable_profile_follow(home)?;
    let invoke = |token: Option<&str>| {
        review_result(home, workspace, ORIGIN, work, Some(trigger), expiry, token)
    };
    let preview = invoke(None)?;
    assert_eq!(
        preview["result_source"],
        json!({"trigger": trigger, "work": work})
    );
    let token = preview["confirmation"].as_str().ok_or("cycle review")?;
    // Both models are installed at the same approved destination. The
    // gateway has not yet reconciled the changed UIA pin into the catalog.
    fs::write(
        &profile_file,
        format!("{defaults}uia_provider = {PERSONAL_PROVIDER:?}\nuia_model = {OTHER_MODEL:?}\n"),
    )?;
    assert!(invoke(None).is_err());
    assert!(invoke(Some(token)).is_err());
    fs::write(&profile_file, defaults)?;
    let reviewed = invoke(None)?;
    assert_eq!(reviewed["revision"], 1);
    let confirmed = reviewed["confirmation"].as_str().ok_or("fresh review")?;
    let applied = invoke(Some(confirmed))?;
    assert_eq!(applied["state"], "applied");
    assert_eq!(applied["fact_digest"], preview["fact_digest"]);
    assert!(applied.get("result_preview").is_none());
    reflection::check(home, profile, workspace, trigger, work, expiry)
}

#[test]
fn grant_work_result_requires_fresh_owner_review_after_coordinator_restart() -> TestResult {
    use crate::personal_uia_capabilities::activity::complete_fixture;
    use crate::personal_uia_memory::RecallDirectory;
    use crate::personal_uia_recall::ProcessorRoutePolicy;
    use harw_runtime::personal_recall::processor_route_for_config;

    const FACT: &str = RESULT_FACT;
    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        profile,
        remote,
        authhub,
        record,
        ..
    } = owner_fixture(root.path())?;
    let host = remote.join("host");
    let epoch = RecordStore::new(&host).next_epoch()?;
    let now = Timestamp::now();
    let send_expiry = now.checked_add(SignedDuration::from_secs(3600))?;
    let expiry = now.checked_add(SignedDuration::from_secs(1800))?;
    let origin = DeviceId::try_from_str(ORIGIN)?;
    let second = DeviceId::try_from_str(OTHER_DEVICE)?;
    for device in [&origin, &second] {
        let target = authhub.block_on(Target::open(&home, device, Some(INSTANCE)))?;
        target.apply_fixture_grant(
            send_expiry,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
        )?;
    }
    let workspace = root.path().join("project");
    fs::create_dir(&workspace)?;
    harw_home::trust::trust_project(&home, &workspace)?;
    let owner = authhub.block_on(Target::open(&home, &origin, Some(INSTANCE)))?;
    let work = complete_fixture(&home, &workspace, &owner)?;
    let completed = JobStore::new(&profile).get(&work)?;
    let directory = owner.instance_dir();
    drop(owner);
    let disclosures = RecallDirectory::new(directory.clone(), Arc::new(open_private(&directory)?));
    let missing = |device: &DeviceId| {
        matches!(
            disclosures.with_current_disclosure(device, FACT, |_| Ok(())),
            Err(HostError::NotFound)
        )
    };
    let invoke = |cwd: &Path, device: &str, until: Timestamp, token: Option<&str>| {
        review_result(&home, cwd, device, &work, None, until, token)
    };

    let first = invoke(&workspace, ORIGIN, expiry, None)?;
    assert_eq!(first["state"], "preview");
    assert_eq!(first["action"], "grant-work-result");
    assert_eq!(
        first["result_source"],
        json!({"work": work, "coordinator_epoch": epoch})
    );
    let stale = first["confirmation"].as_str().ok_or("first confirmation")?;
    assert!(missing(&origin));
    assert!(invoke(&workspace, OTHER_DEVICE, expiry, None).is_err());
    assert!(invoke(root.path(), ORIGIN, expiry, Some(stale)).is_err());
    assert!(invoke(&workspace, ORIGIN, now, None).is_err());
    let beyond = send_expiry.checked_add(SignedDuration::from_secs(1))?;
    assert!(invoke(&workspace, ORIGIN, beyond, None).is_err());

    // Reopen the host record exactly as coordinator startup does. Each CLI
    // invocation also reopens the member, catalog, workspace and job store.
    let successor = RecordStore::new(&host).next_epoch()?;
    assert!(successor > epoch);
    assert!(
        invoke(&workspace, ORIGIN, expiry, Some(stale))
            .unwrap_err()
            .contains(INVALID_CONFIRMATION)
    );
    let preview = invoke(&workspace, ORIGIN, expiry, None)?;
    assert_eq!(preview["result_source"]["coordinator_epoch"], successor);
    assert_ne!(preview["fact_digest"], first["fact_digest"]);
    let token = preview["confirmation"]
        .as_str()
        .ok_or("fresh confirmation")?;
    assert_ne!(token, stale);
    let changed = expiry.checked_sub(SignedDuration::from_secs(60))?;
    assert!(invoke(&workspace, ORIGIN, changed, Some(token)).is_err());
    assert!(missing(&origin) && missing(&second));

    let applied = invoke(&workspace, ORIGIN, expiry, Some(token))?;
    assert_eq!(applied["state"], "applied");
    assert_eq!(applied["fact_digest"], preview["fact_digest"]);
    assert_eq!(applied["revision"], 1);
    assert_eq!(applied["expires_at"], json!(expiry));
    assert!(applied.get("confirmation").is_none());
    assert!(applied.get("result_preview").is_none());
    assert!(missing(&second));
    let disclosure = disclosures.with_current_disclosure(&origin, FACT, |_| Ok(()))?;
    assert_eq!(disclosure.expires_at, expiry);
    assert_eq!(json!(disclosure.fact_digest), preview["fact_digest"]);
    let stored = disclosures
        .open_facts(&disclosure)?
        .read(FACT)?
        .ok_or("approved fact")?;
    let body = preview["result_preview"]
        .as_str()
        .ok_or("missing work receipt")?;
    assert_eq!(stored.body, body);
    assert!(body.starts_with("WorkDriver receipt "));
    assert!(body.contains(&format!(
        "Coordinator epoch at review {successor}, attempt 1, job revision {}.",
        completed.revision,
    )));
    assert!(body.contains("does not establish verification, owner acceptance or publication."));
    assert!(!body.contains("private"));
    assert!(!body.contains(work.as_str()));
    assert!(!body.contains(workspace.to_str().ok_or("workspace path")?));
    assert_eq!(JobStore::new(&profile).get(&work)?, completed);

    let reopened = authhub.block_on(Target::open(&home, &origin, Some(INSTANCE)))?;
    let send = reopened.with_current_work_directory_at_live_epoch(|_, _, current, epoch| {
        assert!(current == &record);
        assert_eq!(epoch.get(), successor);
        reopened.current_send_grant()
    })?;
    let route = record.model_route.as_ref().ok_or("fixture model route")?;
    let processor = processor_route_for_config(
        &ProcessorRoutePolicy::new(&home, &profile)?.load()?,
        &route.provider,
        &route.model,
        record.config_revision,
    )
    .map_err(|_| "fixture processor route")?;
    let permits = |catalog: &PersonalUiaRecord, at| {
        disclosure.permits(
            catalog,
            reopened.member(),
            send.revision,
            send.expires_at,
            &processor,
            at,
        )
    };
    assert!(permits(&record, Timestamp::now()));
    assert!(!permits(&record, expiry));
    let mut revised = record.clone();
    revised.config_revision = record
        .config_revision
        .checked_add(1)
        .ok_or("next revision")?;
    PersonalUiaCatalog::open(&remote.join(STORE).join("catalog"))?
        .compare_and_set(Some(record.config_revision), &revised)?;
    assert!(!permits(&revised, Timestamp::now()));
    assert!(invoke(&workspace, ORIGIN, expiry, None).is_err());
    Ok(())
}

#[test]
fn memory_correction_withdrawal_and_interrupted_forget_survive_restart() -> TestResult {
    use crate::personal_uia_memory::{RecallDirectory, memory_command_fixture, open_fact_store};

    const FACT: &str = "fixture-calendar";
    const ORIGINAL: &str = "Synthetic deadline Monday.";
    const REPLACEMENT: &str = "Synthetic deadline Tuesday.";

    fn token(preview: &Value) -> TestResult<&str> {
        Ok(preview["confirmation"]
            .as_str()
            .ok_or("missing review token")?)
    }

    let root = tempfile::tempdir()?;
    let OwnerFixture {
        home,
        remote,
        authhub,
        registry,
        record,
        ..
    } = owner_fixture(root.path())?;
    let host = remote.join("host");
    let epoch = NonZeroU64::new(RecordStore::new(&host).next_epoch()?).ok_or("initial epoch")?;
    let origin = registry.owner_provisioning_membership(&DeviceId::try_from_str(ORIGIN)?)?;
    let owner = authhub.block_on(Target::open(&home, &origin.device, Some(INSTANCE)))?;
    let now = Timestamp::now();
    owner.apply_fixture_grant(
        now.checked_add(SignedDuration::from_secs(3600))?,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ],
    )?;
    let directory = owner.instance_dir();
    drop(owner);
    let load = || {
        RecallDirectory::new(directory.clone(), Arc::new(open_private(&directory)?))
            .with_current_disclosure(&origin.device, FACT, |_| Ok(()))
    };
    let command = |action: &[&str], body: &str, confirm: Option<&str>| {
        let mut args = vec![
            "harw",
            "--home",
            home.to_str().ok_or("fixture home is not UTF-8")?,
            "uia",
            "memory",
            "--device",
            ORIGIN,
            "--instance",
            INSTANCE,
        ];
        args.extend_from_slice(action);
        if let Some(token) = confirm {
            args.extend(["--confirm", token]);
        }
        let cli = Cli::try_parse_from(args).map_err(|error| error.to_string())?;
        let Some(Command::Uia {
            action: UiaAction::Memory(args),
        }) = cli.command
        else {
            return Err("expected Personal UIA memory command".into());
        };
        memory_command_fixture(&cli.global, args, root.path(), body.as_bytes())
    };

    let expiry = now
        .checked_add(SignedDuration::from_secs(1800))?
        .to_string();
    let mut grant = vec![
        "grant",
        "--fact",
        FACT,
        "--expires-at",
        &expiry,
        "--allow-canonical-readership",
    ];
    let plain = command(&grant, ORIGINAL, None)?;
    assert_eq!(plain["allow_corrections"], false);
    grant.push("--allow-corrections");
    assert!(
        command(&grant, ORIGINAL, Some(token(&plain)?))
            .unwrap_err()
            .contains(INVALID_CONFIRMATION)
    );
    assert!(matches!(load(), Err(HostError::NotFound)));
    let enabled = command(&grant, ORIGINAL, None)?;
    assert_eq!(enabled["allow_corrections"], true);
    assert!(enabled.get("correction_code").is_none());
    let applied = command(&grant, ORIGINAL, Some(token(&enabled)?))?;
    let code = applied["correction_code"].as_str().ok_or("missing code")?;
    let initial = load()?;
    let first_file = open_fact_store(&directory, &initial)?.path_for(FACT)?;

    let message = format!("/correct {FACT} {code} {REPLACEMENT}");
    let receipt = write_completed_message(
        &remote.join(STORE),
        &record,
        instance(&record, epoch),
        &origin,
        &message,
    )?;
    let source = root.path().join("correction.json");
    fs::write(&source, receipt.encode_document()?)?;
    let correct = [
        "correct",
        "--source",
        source.to_str().ok_or("fixture receipt is not UTF-8")?,
        "--allow-canonical-readership",
    ];
    let revoke = ["revoke", "--fact", FACT];
    let forget = ["forget", "--fact", FACT];
    let old_forget = command(&forget, "", None)?;
    let successor = RecordStore::new(&host).next_epoch()?;
    assert!(successor > epoch.get());
    // The completed receipt is still valid. Neither the turn nor its preview
    // writes the replacement without an explicit confirmation.
    let preview = command(&correct, &message, None)?;
    assert!(load()? == initial);
    let changed = command(&correct, &message, Some(token(&preview)?))?;
    assert_eq!(changed["state"], "applied");
    assert_eq!(changed["expires_at"], applied["expires_at"]);
    let corrected = load()?;
    let store = open_fact_store(&directory, &corrected)?;
    let selected = store.path_for(FACT)?;
    assert_eq!(
        store.read(FACT)?.ok_or("missing correction")?.body,
        format!("{REPLACEMENT}\n")
    );
    drop(store);
    assert!(command(&forget, "", Some(token(&old_forget)?)).is_err());

    let withdrawal = command(&revoke, "", None)?;
    assert!(command(&forget, "", Some(token(&withdrawal)?)).is_err());
    let withdrawn = command(&revoke, "", Some(token(&withdrawal)?))?;
    assert_eq!(withdrawn["state"], "applied");
    assert!(command(&correct, &message, None).is_err());
    assert!(open_fact_store(&directory, &corrected).is_err());
    assert!(first_file.exists() && selected.exists());

    // A second link prevents unlinking the private file after the durable
    // tombstone is committed. A fresh coordinator must see that exact revision.
    let alias = root.path().join("held-copy");
    fs::hard_link(&selected, &alias)?;
    let pending = command(&forget, "", None)?;
    let interrupted = token(&pending)?;
    assert!(command(&forget, "", Some(interrupted)).is_err());
    assert!(RecordStore::new(&host).next_epoch()? > successor);
    let retired = load()?;
    assert_eq!(json!(retired.revision), pending["revision"]);
    assert!(matches!(
        open_fact_store(&directory, &retired),
        Err(HostError::Revoked)
    ));
    assert!(command(&correct, &message, None).is_err());
    fs::remove_file(alias)?;
    assert!(
        command(&forget, "", Some(interrupted))
            .unwrap_err()
            .contains(INVALID_CONFIRMATION)
    );
    assert!(selected.exists());
    let retry = command(&forget, "", None)?;
    assert_ne!(token(&retry)?, interrupted);
    let done = command(&forget, "", Some(token(&retry)?))?;
    assert_eq!(done["state"], "applied");
    assert!(!first_file.exists() && !selected.exists());

    let reseed = command(&grant, ORIGINAL, None)?;
    let fresh = command(&grant, ORIGINAL, Some(token(&reseed)?))?;
    let new_code = fresh["correction_code"].as_str().ok_or("fresh code")?;
    assert_ne!(new_code, code);
    let restored = load()?;
    assert!(command(&correct, &message, None).is_err());
    assert!(load()? == restored);
    Ok(())
}

fn add_instance_with_grant(
    remote: &Path,
    original: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    epoch: NonZeroU64,
    expiry: Timestamp,
) -> TestResult<AssistantInstanceId> {
    let state = remote.join(STORE);
    let mut other = original.clone();
    other.instance.instance_id = AssistantInstanceId::parse("other-fixture-uia")?;
    other.canonical_session = SessionId::new();
    let directory = state.join(StoreSlot::Independent.relative_root(&other.instance)?);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory.join("grants"))?;
    PersonalUiaCatalog::open(&state.join("catalog"))?.compare_and_set(None, &other)?;
    private_file(
        &remote.join(FLEET_FILE),
        &serde_json::to_vec(&json!({
            "version": 1, "legacy": original.instance, "additional": [other.instance],
        }))?,
    )?;
    let grants = PersonalUiaGrantStore::from_directory(
        open_private(&directory.join("grants"))?,
        instance(&other, epoch),
        Arc::new(Registry::open(remote.to_path_buf())?),
    )?;
    grants.grant(
        member,
        None,
        expiry,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ],
    )?;
    Ok(other.instance.instance_id)
}

fn configure_routes(profile: &Path) -> TestResult<PathBuf> {
    let providers = profile.join("providers");
    let models = profile.join("models");
    fs::create_dir(&providers)?;
    fs::create_dir(&models)?;
    fs::write(
        profile.join("config.toml"),
        format!("default_provider = {DEFAULT_PROVIDER:?}\ndefault_model = {DEFAULT_MODEL:?}\n"),
    )?;
    for (model, provider) in [
        (PERSONAL_MODEL, PERSONAL_PROVIDER),
        (DEFAULT_MODEL, DEFAULT_PROVIDER),
    ] {
        fs::write(
            models.join(format!("{model}.toml")),
            format!("id = {model:?}\nprovider = {provider:?}\ncontext_window = 32768\n"),
        )?;
    }
    let personal = providers.join(format!("{PERSONAL_PROVIDER}.toml"));
    write_provider(&personal, PERSONAL_PROVIDER, PINNED_ENDPOINT)?;
    write_provider(
        &providers.join(format!("{DEFAULT_PROVIDER}.toml")),
        DEFAULT_PROVIDER,
        "http://127.0.0.1:39103/v1",
    )?;
    Ok(personal)
}

pub(super) fn write_provider(path: &Path, provider: &str, endpoint: &str) -> std::io::Result<()> {
    fs::write(
        path,
        format!(
            "name = {provider:?}\napi = \"openai-chat\"\nbase_url = {endpoint:?}\nauth_header = \"none\"\nenabled = true\n"
        ),
    )
}

fn invoke(home: &Path, device: &str, action: &[&str]) -> Result<Value, String> {
    invoke_for_instance(home, device, INSTANCE, action)
}

fn invoke_for_instance(
    home: &Path,
    device: &str,
    instance: &str,
    action: &[&str],
) -> Result<Value, String> {
    let mut arguments = vec![
        "harw",
        "--home",
        home.to_str().ok_or("fixture home is not UTF-8")?,
        "uia",
        "cycle-personal",
        "--device",
        device,
        "--instance",
        instance,
    ];
    arguments.extend_from_slice(action);
    let cli = Cli::try_parse_from(arguments).map_err(|error| error.to_string())?;
    let Some(Command::Uia {
        action: UiaAction::CyclePersonal(args),
    }) = cli.command
    else {
        return Err("fixture command did not resolve to the Personal UIA cycle".into());
    };
    run_json(&cli.global, args)
}

pub(super) fn synthetic_key(seed: u8) -> TestResult<Vec<u8>> {
    let pair = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32])
        .map_err(|_| "could not generate synthetic public key")?;
    Ok(pair.public_key().as_ref().to_vec())
}

pub(super) fn serve_public_key(socket: &Path, key: Vec<u8>) -> TestResult<tokio::runtime::Runtime> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let listener = {
        let _entered = runtime.enter();
        tokio::net::UnixListener::bind(socket)?
    };
    let path = format!("/v1/keys/harw.node-identity/{COORDINATOR}/public");
    let key = Bytes::from(key);
    runtime.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let key = key.clone();
            let path = path.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: http::Request<hyper::body::Incoming>| {
                    let body =
                        if request.method() == http::Method::GET && request.uri().path() == path {
                            Some(key.clone())
                        } else {
                            None
                        };
                    async move {
                        let status = if body.is_some() {
                            StatusCode::OK
                        } else {
                            StatusCode::NOT_FOUND
                        };
                        http::Response::builder()
                            .status(status)
                            .header("content-type", "application/octet-stream")
                            .body(Full::new(body.unwrap_or_default()))
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Ok(runtime)
}

fn private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(contents)
}

pub(super) fn enroll_fixture(
    remote: &Path,
    tenant: &TenantId,
) -> TestResult<std::sync::Arc<Registry>> {
    enroll_fixture_with_peer(remote, tenant, None)
}

pub(super) fn enroll_fixture_with_peer(
    remote: &Path,
    tenant: &TenantId,
    extra: Option<(&str, u8)>,
) -> TestResult<std::sync::Arc<Registry>> {
    let mut pins = String::new();
    let mut members = Vec::new();
    let devices = [(ORIGIN, 31), (OTHER_DEVICE, 32)].into_iter().chain(extra);
    for (index, (name, seed)) in devices.enumerate() {
        let revision = index + 1;
        let node = NodeId::try_from_str(name)?;
        let device = DeviceId::try_from_str(name)?;
        let public = synthetic_key(seed)?;
        let fingerprint = node_key_fingerprint(&public).ok_or("fixture device pin unavailable")?;
        let hex = public
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        pins.push_str(&format!("{node}|{hex}\n"));
        DeviceRegistry::new(remote).enroll(&DeviceRecord {
            node_id: node.clone(),
            device: device.clone(),
            tenant: tenant.clone(),
            tier: PermissionTier::Owner,
            revoked: false,
            approve_optin: false,
            label: name.to_owned(),
        })?;
        members.push(json!({
            "user": OWNER,
            "device": {"device": device, "node": node, "tenant": tenant, "fingerprint": fingerprint},
            "issued_revision": revision,
            "revoked_revision": null,
        }));
    }
    private_file(&remote.join(PEERS_FILE), pins.as_bytes())?;
    private_file(&remote.join("user-device-membership-v1.lock"), b"")?;
    private_file(
        &remote.join("user-device-membership-v1.json"),
        &serde_json::to_vec(&json!({
            "version": 1, "revision": members.len(), "bindings": members,
        }))?,
    )?;
    Ok(std::sync::Arc::new(Registry::open(remote.to_path_buf())?))
}

pub(super) fn publish_catalog(
    remote: &Path,
    tenant: &TenantId,
    key: &[u8],
) -> TestResult<PersonalUiaRecord> {
    let node = NodeId::try_from_str(COORDINATOR)?;
    let fingerprint = node_key_fingerprint(key).ok_or("fixture coordinator pin unavailable")?;
    let record = PersonalUiaRecord {
        created_at: None,
        lifecycle: Default::default(),
        profile_policy: None,
        instance: AssistantInstanceKey {
            scope: AssistantScope {
                issuer: node.clone(),
                issuer_key_fingerprint: fingerprint,
                tenant: tenant.clone(),
                user_id: OWNER.to_owned(),
            },
            instance_id: AssistantInstanceId::parse(INSTANCE)?,
        },
        coordinator_node: node,
        coordinator_key: fingerprint,
        canonical_session: SessionId::new(),
        definition: DefinitionRef {
            id: "harwness.agent.fixture-uia@1".into(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"installed fixture definition"),
        },
        config_revision: NonZeroU64::MIN,
        model_route: Some(PersonalUiaModelRoute {
            provider: ProviderId::try_from_str(PERSONAL_PROVIDER)?,
            model: ModelId::try_from_str(PERSONAL_MODEL)?,
        }),
    };
    PersonalUiaCatalog::open(&remote.join(STORE).join("catalog"))?
        .compare_and_set(None, &record)?;
    private_file(
        &remote.join(CONFIG_FILE),
        &serde_json::to_vec(&Config {
            version: 1,
            owner: record.instance.scope.clone(),
            instance: record.instance.instance_id.clone(),
        })?,
    )?;
    Ok(record)
}

pub(super) fn write_completed_turn(
    state: &Path,
    record: &PersonalUiaRecord,
    instance: AssistantInstanceRef,
    member: &VerifiedUserMembership,
) -> TestResult<AssistantOwnerWorkReference> {
    write_completed_message(state, record, instance, member, OBJECTIVE)
}

fn write_completed_message(
    state: &Path,
    record: &PersonalUiaRecord,
    instance: AssistantInstanceRef,
    member: &VerifiedUserMembership,
    text: &str,
) -> TestResult<AssistantOwnerWorkReference> {
    write_fixture_message(state, record, instance, member, text, true)
}

fn write_fixture_message(
    state: &Path,
    record: &PersonalUiaRecord,
    instance: AssistantInstanceRef,
    member: &VerifiedUserMembership,
    text: &str,
    completed: bool,
) -> TestResult<AssistantOwnerWorkReference> {
    let store = TranscriptStore::new(&state.join("transcripts"));
    let start = harw_session_store::head(&store, &record.canonical_session)?.next_sequence;
    let suffix = if start == 0 {
        String::new()
    } else {
        format!("-{start}")
    };
    let request = ItemId::try_from_str(&format!("fixture-client-request{suffix}"))?;
    let caller = ClientIdentity {
        principal: Principal::trusted_ingress(
            PrincipalKind::Human,
            format!("device:{}", member.device),
            IngressSurface::Gateway,
            PermissionTier::Owner,
        ),
        tenant: Some(member.tenant.clone()),
        caps: ClientCaps::NONE,
        device: Some(member.device.clone()),
        authenticated_node: Some(member.node.clone()),
        authenticated_key_fingerprint: Some(member.key_fingerprint),
        actor: ApprovalActor::Operator {
            id: member.user_id.clone(),
        },
        label: "fixture origin".into(),
        zone: TrustZone::Remote,
        strength: AuthStrength::MutualTls,
        connection: ConnectionId(1),
        agent: None,
    };
    let user = canonical_persistent_uia_user_message_id(&record.instance, &caller, &request)?;
    let assistant = ItemId::try_from_str(&format!("fixture-final-reply{suffix}"))?;
    let text_digest = ContentDigest::of(text.as_bytes());
    let user_item = TurnItem::UserMessage(UserMessageItem {
        id: user.clone(),
        content: vec![ContentPart::Text { text: text.into() }],
        files: Vec::new(),
        file_context: String::new(),
    });
    let reply_item = TurnItem::AssistantMessage(AssistantMessageItem {
        id: assistant.clone(),
        content: vec![ContentPart::Text {
            text: "I can review that file.".into(),
        }],
        phase: Some(MessagePhase::FinalAnswer),
    });
    // An assistant item alone leaves the turn unconfirmed. The v1 lifecycle
    // marker records the author's actual sequence in this conversation.
    let rows = [
        (RecordKind::Item, serde_json::to_value(user_item)?),
        (RecordKind::Item, serde_json::to_value(reply_item)?),
        (
            RecordKind::Lifecycle,
            json!({
                "marker": "personal_uia_submit_complete", "version": 1,
                "config_revision": record.config_revision, "user_sequence": start,
                "user_message": user, "assistant_message": assistant, "text_digest": text_digest,
            }),
        ),
    ];
    for (offset, (kind, payload)) in rows.into_iter().enumerate() {
        if !completed && kind == RecordKind::Lifecycle {
            break;
        }
        let sequence = start + u64::try_from(offset)?;
        let snapshot = (sequence != 0)
            .then(|| store.snapshot_reader(&record.canonical_session, 32 * 1024))
            .transpose()?;
        store.append_after_snapshot(
            &TranscriptRecord {
                session_id: record.canonical_session.clone(),
                thread: ThreadRef::try_from_str(record.canonical_session.as_str())?,
                sequence,
                recorded_at: Timestamp::now(),
                kind,
                payload,
            },
            snapshot.as_ref(),
        )?;
    }
    Ok(AssistantOwnerWorkReference {
        version: AssistantOwnerWorkReference::VERSION,
        instance,
        config_revision: record.config_revision,
        client_request_id: request,
        user_message: user,
        assistant_message: assistant,
        text_digest,
    })
}
