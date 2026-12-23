//! Exercise the real Owner CLI, SDK and mounted FleetSubmissions on one gateway.
//! All keys, memberships, model traffic and durable records belong to this fixture.

#[path = "cycle_admission/observer.rs"]
mod observer;
#[path = "cycle_admission/reattach.rs"]
mod reattach;
#[path = "cycle_admission/worker.rs"]
mod worker;

use clap::Parser as _;
use harw_session_store::{JobListQuery, JobStore, TriggerAdmissionStore};
use harw_types::WorkId;
use harwness_sdk as sdk;

use super::*;
use crate::{
    cli::{Cli, Command, UiaAction},
    personal_uia_cycle::{run_json, trigger_key},
    personal_uia_grant::Target,
    personal_uia_provision::provision_fixture,
};

const PHONE: &str = "cycle-phone";
const TRIGGER: &str = "fixture-readme";
const OBJECTIVE: &str = "Check whether the fixture README has a Usage heading.";

// NodeCredentials supplies the wrapped handshake transcript. The fixture
// handset signs it exactly once with the key whose public half was enrolled.
struct PhoneKey(LocalNode);

impl sdk::NodeSigner for PhoneKey {
    fn sign<'a>(
        &'a self,
        key_id: &'a str,
        message: &'a [u8],
    ) -> sdk::BoxFuture<'a, Result<Vec<u8>, sdk::SigningError>> {
        Box::pin(async move {
            if key_id != self.0.node_id().as_str() {
                return Err(sdk::SigningError);
            }
            self.0
                .signer
                .sign(message)
                .await
                .map_err(|_| sdk::SigningError)
        })
    }
}

pub(super) fn phone_client(
    root: &Path,
    server: &sdk::ConnectionProfile,
    phone: &TestNode,
    storage: &str,
) -> TestResult<sdk::AssistantPresentationClient> {
    let credentials = sdk::NodeCredentials::new(
        phone.id.as_str(),
        phone.identity.public_key.clone(),
        PhoneKey(phone.local.clone()),
    )?;
    let context = sdk::NodeContext::new(credentials, std::slice::from_ref(server))?
        .with_onion_storage(
            root.join(format!("{storage}-state")),
            root.join(format!("{storage}-cache")),
        );
    Ok(context.assistant_presentation(server)?)
}

struct Owner<'a> {
    home: &'a Path,
    instance: &'a AssistantInstanceId,
}

impl Owner<'_> {
    async fn command(
        &self,
        command: &str,
        args: &[&str],
        confirm: Option<&str>,
    ) -> TestResult<Value> {
        let argv: Vec<String> = [
            "harw",
            "--json",
            "--home",
            self.home.to_str().ok_or("home")?,
            "uia",
            command,
            "--device",
            PHONE,
            "--instance",
            self.instance.as_str(),
        ]
        .into_iter()
        .chain(args.iter().copied())
        .chain(confirm.into_iter().flat_map(|token| ["--confirm", token]))
        .map(str::to_owned)
        .collect();
        // Both Owner commands use their own runtime for the real AuthHub lookup.
        tokio::task::spawn_blocking(move || -> TestResult<Value> {
            let cli = Cli::try_parse_from(argv)?;
            match cli.command {
                Some(Command::Uia {
                    action: UiaAction::CyclePersonal(args),
                }) => Ok(run_json(&cli.global, args)?),
                Some(Command::Uia {
                    action:
                        UiaAction::ConfigurePersonalModel {
                            device,
                            instance,
                            selection,
                            confirm,
                        },
                }) => {
                    let (_, report) = crate::personal_uia_model::configure(
                        &cli.global,
                        &device,
                        instance.as_deref(),
                        &selection,
                        confirm.as_deref(),
                    )?;
                    Ok(report)
                }
                _ => Err("unexpected Owner command".into()),
            }
        })
        .await?
    }

    async fn prepare(
        &self,
        root: &Path,
        source: &sdk::AssistantOwnerWorkReference,
    ) -> TestResult<Value> {
        let document = root.join("source.json");
        fixture_key(&document, &source.encode_document()?)?;
        let workspace = root.join("workspace");
        fs::create_dir(&workspace)?;
        fs::write(workspace.join("README.md"), worker::README)?;
        harw_home::trust::trust_project(self.home, &workspace)?;
        let now = Timestamp::now();
        let spec = root.join("review.json");
        fixture_key(
            &spec,
            &serde_json::to_vec(&json!({
                "trigger_id": TRIGGER,
                "workspace": workspace.canonicalize()?,
                "due_at": now.checked_sub(SignedDuration::from_secs(60))?,
                "expires_at": now.checked_add(SignedDuration::from_secs(1800))?,
                "token_budget": 2048,
                "cycle": {
                    "schema_version": 1,
                    "objective": OBJECTIVE,
                    "read_targets": {"readme": "README.md"},
                    "acceptance": {"heading": {"target": "readme", "must_contain": ["## Usage"]}},
                    "limits": {
                        "max_transitions": 8, "max_chain_depth": 0, "max_spawn_depth": 0,
                        "max_parallel_segments": 1, "max_stall_transitions": 2,
                    },
                },
            }))?,
        )?;
        let prepare = [
            "prepare-for-device",
            "--source",
            document.to_str().ok_or("source")?,
            "--spec",
            spec.to_str().ok_or("spec")?,
        ];
        let review = self.command("cycle-personal", &prepare, None).await?;
        assert_eq!(review["state"], "preview");
        assert_eq!(review["action"], "prepare_for_device");
        assert_eq!(review["device"], PHONE);
        assert_eq!(review["review"]["request"]["spec"]["objective"], OBJECTIVE);
        let token = review["confirmation"]
            .as_str()
            .ok_or("missing Owner confirmation")?;
        let prepared = self
            .command("cycle-personal", &prepare, Some(token))
            .await?;
        assert_eq!(prepared["state"], "prepared_for_device");
        assert_eq!(prepared["work_id"], review["work_id"]);
        assert_eq!(prepared["approval_digest"], review["approval_digest"]);
        assert_eq!(prepared["launch"], "not_requested");
        Ok(prepared)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor for verified Client Onion admission"]
async fn live_onion_owner_prepares_and_sdk_confirms_one_personal_cycle_from_a_real_receipt()
-> TestResult {
    tokio::time::timeout(Duration::from_secs(720), Box::pin(run(None, false))).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor and HARW_DETACHED_TEST_BIN pointing to the Linux harw CLI with onion"]
async fn live_onion_sdk_recovers_one_verified_detached_cycle_after_losing_the_start_ack()
-> TestResult {
    if std::env::var_os("HARW_DETACHED_TEST_BIN").is_none() {
        return Err("select the fixture CLI with --with-cli".into());
    }
    let script = Arc::new(worker::Script::default());
    tokio::time::timeout(Duration::from_secs(720), Box::pin(run(Some(script), false))).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor and HARW_DETACHED_TEST_BIN pointing to the Linux harw CLI with onion"]
async fn live_onion_sdk_observer_reattaches_after_completion_with_an_independent_pending_approval()
-> TestResult {
    if std::env::var_os("HARW_DETACHED_TEST_BIN").is_none() {
        return Err("select the fixture CLI with --with-cli".into());
    }
    let script = Arc::new(worker::Script::default());
    tokio::time::timeout(Duration::from_secs(720), Box::pin(run(Some(script), true))).await?
}

struct Detached<'a> {
    script: &'a worker::Script,
    peer: observer::Observer,
    pair: Option<reattach::Pair<'a>>,
}

async fn run(script: Option<Arc<worker::Script>>, separate_approval: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    if profile != home.join("profiles/default") {
        return Err("cycle fixture requires the default profile".into());
    }
    let mut model = match &script {
        Some(script) => script.start().await?,
        None => LoopbackModel::start().await?,
    };
    write_model_profile(&home, &profile, model.address)?;
    let gateway = wrapped_node("cycle-gateway", 55)?;
    let phone = node(PHONE, 56)?;
    let device = DeviceId::try_from_str(PHONE)?;
    let tenant = TenantId::try_from_str("cycle-tenant")?;
    let mut serve = RemoteServeConfig::new(
        &profile.join(crate::session_serve::STATE_DIR_NAME),
        &home,
        &profile,
    );
    let remote = serve.remote_dir();
    private_dir(&remote)?;
    let observer = script
        .as_ref()
        .map(|_| node(observer::PHONE_ID, 57))
        .transpose()?;
    let mut devices = vec![(&phone, device.clone(), OWNER, 1)];
    if let Some(other) = &observer {
        devices.push((other, DeviceId::try_from_str(observer::PHONE_ID)?, OWNER, 2));
    }
    let (pins, text) = enroll_devices(&remote, &tenant, &devices)?;
    serve.peer_pins_digest = Some(*blake3::hash(text.as_bytes()).as_bytes());
    // Grant no global default. Only this enrolled Owner is an approval device.
    let registry = DeviceRegistry::new(&remote);
    let mut rows = registry.records()?;
    assert_eq!(rows.len(), devices.len());
    let mut policy = String::new();
    for row in &mut rows {
        assert!(!row.approve_optin);
        row.approve_optin = row.device == device;
        policy.push_str(&row.render());
        policy.push('\n');
    }
    assert_eq!(rows.iter().filter(|row| row.approve_optin).count(), 1);
    fs::write(registry.path(), policy)?;
    let _socket = persona::owner_socket(&home, &gateway)?;
    let created = provision_fixture(&home, &device, DEFINITION).await?;
    let owner = Owner {
        home: &home,
        instance: &created.instance.instance_id,
    };
    let route = owner
        .command("configure-personal-model", &["--from-profile"], None)
        .await?;
    let token = route["confirmation"]
        .as_str()
        .ok_or("missing model confirmation")?;
    let applied = owner
        .command("configure-personal-model", &["--from-profile"], Some(token))
        .await?;
    assert_eq!(applied["state"], "applied");

    // Only the separate hosted session uses this provider. The personal
    // conversation and detached worker keep the reviewed loopback route.
    let hosted: Arc<dyn ModelProvider> = if separate_approval {
        serve.tier = PermissionTier::Operator;
        serve.approval_device = Some(device.clone());
        Arc::new(approval_route::RequestWrite)
    } else {
        Arc::new(harw_core::RecordingModelProvider::new())
    };
    let ingress = Box::pin(start_remote_ingress(
        &serve,
        hosted,
        gateway.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(pins)),
        None,
    ))
    .await?;
    let result: TestResult = async {
        assert!(ingress.host.persistent_uia_history_available());
        assert!(ingress.host.persistent_uia_job_status_available());
        let target = Target::open(&home, &device, Some(owner.instance.as_str())).await?;
        target.apply_fixture_grant(
            Timestamp::now().checked_add(SignedDuration::from_secs(3600))?,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
                AssistantCapability::ObserveActivity,
                AssistantCapability::DelegateTasks,
            ],
        )?;
        let intake = ingress.intake();
        let onion = OnionServer::launch_verified(
            OnionServerConfig::new(
                root.path().join("server-state"),
                root.path().join("server-cache"),
            ),
            |_| {},
            move |stream| {
                let intake = intake.clone();
                async move {
                    let _ = intake.serve_onion(stream, TOR_STEP).await;
                }
            },
        )
        .await?;
        let exercise: TestResult = async {
            if !onion.wait_reachable(TOR_BOOTSTRAP).await {
                return Err("cycle fixture Client Onion never became reachable".into());
            }
            let key = gateway
                .identity
                .public_key
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let server = sdk::ConnectionProfile::from_json(
                &json!({
                    "version": 1, "label": "Personal cycle fixture",
                    "server_node_id": gateway.id, "server_public_key_hex": key,
                    "onion": onion.locator().to_string(),
                })
                .to_string(),
            )?;
            let client = phone_client(root.path(), &server, &phone, "client")?;
            let detached = match (script.as_deref(), observer.as_ref()) {
                (Some(script), Some(other)) => {
                    let peer = Box::pin(observer::Observer::open(
                        root.path(),
                        &owner,
                        other,
                        &server,
                    ))
                    .await?;
                    let pair = separate_approval.then_some(reattach::Pair {
                        serve: &serve,
                        ingress: &ingress,
                        gateway: &gateway,
                        sender: &phone,
                        reader: other,
                    });
                    Some(Detached { script, peer, pair })
                }
                (None, None) if !separate_approval => None,
                _ => return Err("missing detached observer fixture".into()),
            };
            let jobs = JobStore::new(&profile);
            Box::pin(confirm_and_recover(
                root.path(),
                &owner,
                &target,
                &jobs,
                &client,
                &mut model,
                detached,
            ))
            .await
        }
        .await;
        onion.stop_and_join().await;
        exercise
    }
    .await;
    ingress.shutdown().await;
    result
}

async fn confirm_and_recover(
    root: &Path,
    owner: &Owner<'_>,
    target: &Target,
    jobs: &JobStore,
    client: &sdk::AssistantPresentationClient,
    model: &mut LoopbackModel,
    detached: Option<Detached<'_>>,
) -> TestResult {
    let discovery = client
        .discover(&DiscoveryRequest::default())
        .await
        .map_err(|error| format!("cycle discovery failed ({error})"))?;
    let [entry] = discovery.entries.as_slice() else {
        return Err("expected exactly one provisioned and granted Personal UIA".into());
    };
    assert!(entry.instance.key == target.record().instance);
    assert_eq!(entry.config_revision, target.record().config_revision);
    let mut selection = sdk::PersonalUiaSelection::default();
    let presentation = client
        .presentation(&entry.instance)
        .await
        .map_err(|error| format!("cycle presentation failed ({error})"))?;
    selection.select(presentation)?;
    let mut chat = client
        .open_conversation(&selection)
        .await
        .map_err(|error| format!("cycle chat open failed ({error})"))?;
    assert!(chat.page(None, NonZeroU16::MIN).await?.can_submit);
    let intent = chat.prepare_submit(OBJECTIVE)?;
    let receipt = intent.receipt_handle();
    assert!(!receipt.has_owner_work_reference());
    let sdk::AssistantSubmitOutcome::Completed {
        user_message,
        assistant_message,
    } = chat.submit_prepared(intent).await?
    else {
        return Err("fixture message did not produce a durable receipt".into());
    };
    drop(chat);
    let request = next_request(&mut model.requests).await?;
    assert_eq!(request["model"], MODEL);
    assert!(request.to_string().contains(OBJECTIVE));
    let source = receipt.export_owner_work_reference()?;
    assert!(source.instance == entry.instance);
    assert_eq!(source.user_message, user_message);
    assert_eq!(source.assistant_message, assistant_message);
    assert_eq!(source.text_digest, ContentDigest::of(OBJECTIVE.as_bytes()));

    let parked = if let Some(Detached {
        peer,
        pair: Some(pair),
        ..
    }) = &detached
    {
        let status = client.lookup_submit_receipt(&selection, &receipt).await?;
        assert!(matches!(status, sdk::AssistantSubmitStatus::Completed {
            user_message: user, assistant_message: reply
        } if user == user_message && reply == assistant_message));
        let history = client.open_history(&selection).await?;
        let pair_page = history
            .page(None, NonZeroU16::new(3).ok_or("pair limit")?)
            .await?;
        let [user, reply] = pair_page.messages.as_slice() else {
            return Err("expected exactly one canonical turn before worker launch".into());
        };
        assert!(pair_page.next.is_none() && !user.truncated && !reply.truncated);
        assert_eq!(user.id, user_message);
        assert_eq!(reply.id, assistant_message);
        drop(history);
        let cursor = peer.read_pair(&pair_page.messages, None).await?;
        let approval = Box::pin(pair.park(&target.record().canonical_session)).await?;
        Some((approval, pair_page.messages, cursor))
    } else {
        None
    };

    let triggers = TriggerAdmissionStore::new(&target.instance_dir());
    let key = trigger_key(target.record(), WorkId::try_from_str(TRIGGER)?)?;
    let no_admission = || -> TestResult {
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
        assert!(triggers.get(&key)?.is_none());
        Ok(())
    };
    no_admission()?;
    let prepared = owner.prepare(root, &source).await?;
    no_admission()?;
    let work_id = WorkId::try_from_str(prepared["work_id"].as_str().ok_or("work ID")?)?;
    let pending = if let Some(Detached { script, peer, .. }) = &detached {
        let worker = script.install(owner.home, root, &work_id)?;
        Box::pin(peer.refuse_preview(&selection, &receipt)).await?;
        no_admission()?;
        Some((worker, peer))
    } else {
        None
    };
    let confirmation = client
        .preview_cycle(&selection, &receipt)
        .await
        .map_err(|error| format!("cycle preview failed ({error})"))?;
    let offer = confirmation.offer().clone();
    assert!(offer.source == source);
    assert_eq!(offer.activity.trigger_id.as_str(), TRIGGER);
    assert_eq!(offer.activity.work_id, work_id);
    assert_eq!(
        serde_json::to_value(offer.approval_digest)?,
        prepared["approval_digest"]
    );
    assert_eq!(offer.token_budget.get(), 2048);
    assert_eq!((offer.read_targets.get(), offer.checks.get()), (1, 1));
    let redacted = serde_json::to_string(&offer)?;
    assert!(!redacted.contains(OBJECTIVE) && !redacted.contains("README.md"));

    // Persist the status selector before the only mutation. Recovery below
    // uses this document even if the device no longer has the receipt.
    let saved = root.join("activity.json");
    fixture_key(&saved, &confirmation.export_activity()?)?;
    let expected = serde_json::to_value(&offer.activity)?;
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&saved)?)?,
        expected
    );
    no_admission()?;
    let work = &offer.activity.work_id;
    if let Some(store) = harw_job_store::RecordStore::<()>::open_existing_ambient(jobs.root())? {
        assert!(
            store
                .read_sidecar("personal-cycle-launches", work.as_str())?
                .is_none()
        );
    }
    let (activity, completed) = if let Some((worker, peer)) = pending {
        let document = fs::read(&saved)?;
        assert!(!std::str::from_utf8(&document)?.contains(source.client_request_id.as_str()));
        // Only the selector is imported. The two message IDs check the
        // history that the second phone reads under its separate grant.
        let watch = peer.watch(document, user_message, assistant_message)?;
        let activity = Box::pin(worker.observe_running_and_wait(
            confirmation,
            &mut model.requests,
            client,
            &selection,
            &receipt,
            &watch,
        ))
        .await?;
        if let Some((approval, messages, cursor)) = parked {
            let stored = jobs.get(work)?;
            assert_eq!(stored.job.state, harw_job_runtime::JobState::Completed);
            assert_eq!(stored.lease_epoch, 1);
            Box::pin(approval.reattach_twice()).await?;
            let next = peer.read_pair(&messages, Some(&cursor)).await?;
            peer.read_pair(&messages, Some(&next)).await?;
            let history = client.open_history(&selection).await?;
            let after = history
                .page(None, NonZeroU16::new(3).ok_or("pair limit")?)
                .await?;
            assert!(after.next.is_none() && after.messages == messages);
            assert_eq!(jobs.get(work)?, stored);
            approval.still_pending()?;
        }
        let terminal = Box::pin(watch.finish_and_revoke()).await?;
        (activity, Some((worker, terminal)))
    } else {
        let reply = confirmation
            .confirm(&selection)
            .await
            .map_err(|error| format!("cycle confirmation failed ({error})"))?;
        assert!(reply.state == sdk::AssistantCycleStartState::Admitted);
        assert!(reply.offer == offer);
        receipt.purge();
        (selection.import_activity(&fs::read(&saved)?)?, None)
    };
    assert!(!receipt.has_owner_work_reference());

    let schedule = triggers.get(&key)?.ok_or("missing admitted trigger")?;
    assert_eq!(schedule.occurrence_id().as_ref(), Some(work));
    assert_eq!(schedule.approval, offer.approval_digest);
    let stored = jobs.get(work)?;
    assert_eq!(
        jobs.list(&JobListQuery::default())?.jobs,
        vec![stored.clone()]
    );
    let status = client
        .read_activity(&selection, &activity)
        .await
        .map_err(|error| format!("cycle activity read failed ({error})"))?;
    assert_eq!(status.job_revision, stored.revision);
    let recovered = owner
        .command(
            "cycle-personal",
            &["recover", "--trigger", TRIGGER, "--work", work.as_str()],
            None,
        )
        .await?;
    assert_eq!(recovered["activity"], expected);
    assert_eq!(recovered["status"]["revision"], stored.revision);
    if let Some((worker, observed)) = &completed {
        // The second phone's revocation must leave the sender's live authority intact.
        assert_eq!(observed, &status);
        worker.check_completion(root, &stored, &status, &recovered, &mut model.requests)?;
    } else {
        assert_eq!(stored.job.state, harw_job_runtime::JobState::Ready);
        assert_eq!(stored.lease_epoch, 0);
        assert_eq!(status.state, sdk::AssistantActivityState::Ready);
        assert!(status.result.is_none());
        assert_eq!(recovered["status"]["state"], "ready");
        assert!(recovered["result"].is_null());
    }
    assert_eq!(jobs.list(&JobListQuery::default())?.jobs, vec![stored]);
    assert!(matches!(
        model.requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}
