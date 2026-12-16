//! Owner selection and automatic model changes on one running gateway.
//! TCP exercises composition only. Assistant traffic uses the real Client Onion.

use clap::Parser as _;
use harw_protocol::uia::AssistantAvailability;

use super::*;

mod multiple;

const SECOND: &str = "fixture-follow-second";
const ROLLBACK_TEXT: &str = "Hold this reply across a provider rollback.";
const FIRST_TEXT: &str = "Keep this synthetic message across model changes.";
const SECOND_TEXT: &str = "Reply using the new profile model.";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_follow_profile_reconciles_the_running_loopback_gateway() -> TestResult {
    tokio::time::timeout(
        Duration::from_secs(30),
        Box::pin(run(FixtureCarrier::Loopback)),
    )
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor for production Client Onion admission"]
async fn live_onion_follow_profile_rebinds_history_and_refuses_changed_destination() -> TestResult {
    tokio::time::timeout(
        Duration::from_secs(720),
        Box::pin(run(FixtureCarrier::Onion)),
    )
    .await?
}

async fn owner_command(
    home: &Path,
    device: &DeviceId,
    instance: &AssistantInstanceId,
    confirm: Option<&str>,
) -> TestResult<Value> {
    let args = [
        "harw",
        "--home",
        home.to_str().ok_or("invalid fixture home")?,
        "--json",
        "uia",
        "configure-personal-model",
        "--device",
        device.as_str(),
        "--instance",
        instance.as_str(),
        "--follow-profile",
    ];
    let argv: Vec<String> = args
        .into_iter()
        .chain(confirm.into_iter().flat_map(|token| ["--confirm", token]))
        .map(str::to_owned)
        .collect();
    tokio::task::spawn_blocking(move || -> TestResult<Value> {
        let cli = crate::cli::Cli::try_parse_from(argv)?;
        let Some(crate::cli::Command::Uia {
            action:
                crate::cli::UiaAction::ConfigurePersonalModel {
                    device,
                    instance,
                    selection,
                    confirm,
                },
        }) = cli.command
        else {
            return Err("wrong Owner command".into());
        };
        let (_, report) = crate::personal_uia_model::configure(
            &cli.global,
            &device,
            instance.as_deref(),
            &selection,
            confirm.as_deref(),
        )?;
        Ok(report)
    })
    .await?
}

fn pin(profile: &Path, model: &str) -> TestResult {
    // Leave the ordinary chat default on A. Only the UIA pin moves.
    let contents = format!(
        "active_uia_definition = {DEFINITION:?}\ndefault_provider = {PROVIDER:?}\ndefault_model = {MODEL:?}\nuia_provider = {PROVIDER:?}\nuia_model = {model:?}\n"
    );
    let temp = profile.join("config.toml.new");
    fs::write(&temp, contents)?;
    fs::rename(temp, profile.join("config.toml"))?;
    Ok(())
}

async fn run(carrier: FixtureCarrier) -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    if profile != home.join("profiles/default") {
        return Err("follow fixture needs the default profile".into());
    }
    let mut model = LoopbackModel::start().await?;
    write_model_profile(&home, &profile, model.address)?;
    fs::write(
        profile.join("models").join(format!("{SECOND}.toml")),
        format!("id = {SECOND:?}\nprovider = {PROVIDER:?}\ncontext_window = 32768\n"),
    )?;
    pin(&profile, MODEL)?;

    let gateway = wrapped_node("follow-gateway", 40)?;
    let phone = wrapped_node("follow-phone", 41)?;
    let tenant = TenantId::try_from_str("follow-tenant")?;
    let device = DeviceId::try_from_str("follow-owner")?;
    let mut serve = RemoteServeConfig::new(
        &profile.join(crate::session_serve::STATE_DIR_NAME),
        &home,
        &profile,
    );
    shared_profile::seed(&mut serve, &tenant).await?;
    let remote = serve.remote_dir();
    private_dir(&remote)?;
    let (pins, text) = enroll_devices(&remote, &tenant, &[(&phone, device.clone(), OWNER, 1)])?;
    serve.peer_pins_digest = Some(*blake3::hash(text.as_bytes()).as_bytes());
    let _socket = persona::owner_socket(&home, &gateway)?;
    multiple::install(&home, &profile)?;
    let created =
        crate::personal_uia_provision::provision_fixture(&home, &device, DEFINITION).await?;
    let state = remote.join(STORE);
    let catalog = PersonalUiaCatalog::open(&state.join("catalog"))?;
    let instance_id = &created.instance.instance_id;
    let preview = owner_command(&home, &device, instance_id, None).await?;
    assert_eq!(preview["state"], "preview");
    assert!(catalog.read(&created.instance)?.as_ref() == Some(&created));
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing Owner confirmation")?;
    let applied = owner_command(&home, &device, instance_id, Some(token)).await?;
    assert_eq!(applied["state"], "applied");
    let first = catalog
        .read(&created.instance)?
        .ok_or("missing configured UIA")?;
    let registry = Arc::new(Registry::open(remote.clone())?);
    let member = registry.owner_provisioning_membership(&device)?;
    let config = harw_config::discover_config(&[home.clone(), profile.clone()])?;
    let digest = crate::personal_uia_model::profile_destination(&config, PROVIDER)?;
    let policy = first
        .profile_policy
        .as_ref()
        .ok_or("Owner policy missing")?;
    assert_eq!(policy.owner_device, device);
    assert_eq!(policy.membership_revision, member.issued_revision);
    assert_eq!(policy.destinations.len(), 1);
    assert!(policy.destinations.get(PROVIDER) == Some(&digest));
    assert_eq!(first.canonical_session, created.canonical_session);
    let route = first.model_route.as_ref().ok_or("missing route A")?;
    assert_eq!(route.provider.as_str(), PROVIDER);
    assert_eq!(route.model.as_str(), MODEL);

    let siblings = Box::pin(multiple::Siblings::configure(
        &home, &device, &first, &registry,
    ))
    .await?;
    let listener = match carrier {
        FixtureCarrier::Loopback => Some(TcpListener::bind("127.0.0.1:0").await?),
        FixtureCarrier::Onion => None,
    };
    let ingress = Box::pin(start_remote_ingress(
        &serve,
        Arc::new(harw_core::RecordingModelProvider::new()),
        gateway.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(pins)),
        listener,
    ))
    .await?;
    let result = async {
        assert!(ingress.host.persistent_uia_history_available());
        let epoch = RecordStore::new(&remote.join("host")).durable_epoch()?;
        let instance = AssistantInstanceRef {
            key: first.instance.clone(),
            coordinator: CoordinatorRef {
                node: gateway.id.clone(),
                key_fingerprint: first.coordinator_key,
                epoch,
            },
        };
        let grants = PersonalUiaGrantStore::from_directory(
            open_private(&state.join("grants"))?,
            instance.clone(),
            registry,
        )?;
        grants.grant(
            &member,
            None,
            Timestamp::now().checked_add(SignedDuration::from_secs(3600))?,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
        )?;
        let binding = Binding {
            profile: &profile,
            catalog: &catalog,
            first: &first,
            siblings: &siblings,
            instance: &instance,
        };
        match carrier {
            FixtureCarrier::Loopback => {
                binding.follow_second().await?;
                assert!(matches!(
                    model.requests.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
            }
            FixtureCarrier::Onion => {
                Box::pin(binding.exercise_onion(
                    root.path(),
                    &ingress,
                    &gateway,
                    &phone,
                    &mut model,
                ))
                .await?;
            }
        }
        assert_eq!(
            RecordStore::new(&remote.join("host")).durable_epoch()?,
            epoch
        );
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }
    .await;
    if result.is_ok() && matches!(carrier, FixtureCarrier::Loopback) {
        let second = catalog.read(&first.instance)?.ok_or("missing route B")?;
        return shutdown_during_refresh(ingress, &profile, &catalog, &second).await;
    }
    ingress.shutdown().await;
    result
}

async fn shutdown_during_refresh(
    ingress: RemoteIngress,
    profile: &Path,
    catalog: &PersonalUiaCatalog,
    second: &PersonalUiaRecord,
) -> TestResult {
    let host = ingress.host.clone();
    let (waiting, release, mut stop) = ingress
        .profile_watch
        .as_ref()
        .ok_or("profile watch was not started")?
        .pause_next_publish()?;
    // Prepare a valid B -> A change and hold the blocking worker before it
    // enters the publication locks. No timer is used to infer readiness.
    pin(profile, MODEL)?;
    waiting.await?;
    let mut shutdown = Box::pin(ingress.shutdown());
    tokio::select! {
        biased;
        () = &mut shutdown => return Err("shutdown left a profile refresh running".into()),
        signalled = stop.changed() => signalled?,
    }
    assert!(*stop.borrow());
    assert!(stop.has_changed().is_ok());
    release
        .send(())
        .map_err(|_| "profile refresh was detached")?;
    shutdown.await;
    assert!(stop.has_changed().is_err());
    assert!(!host.is_draining());
    assert!(catalog.read(&second.instance)?.as_ref() == Some(second));
    Ok(())
}

struct Binding<'a> {
    profile: &'a Path,
    catalog: &'a PersonalUiaCatalog,
    first: &'a PersonalUiaRecord,
    siblings: &'a multiple::Siblings,
    instance: &'a AssistantInstanceRef,
}

impl Binding<'_> {
    async fn follow_second(&self) -> TestResult<PersonalUiaRecord> {
        let mut expected = (*self.first).clone();
        expected.config_revision = expected
            .config_revision
            .checked_add(1)
            .ok_or("revision exhausted")?;
        expected.model_route.as_mut().ok_or("missing route")?.model =
            ModelId::try_from_str(SECOND)?;
        pin(self.profile, SECOND)?;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let row = self
                    .catalog
                    .read_for_coordinator(self.instance)?
                    .ok_or("UIA disappeared")?;
                if row != *self.first {
                    // The coordinator, session, definition and reviewed destination stay fixed.
                    assert!(row == expected);
                    if self.siblings.followed(self.catalog)? {
                        return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(row);
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?
    }

    async fn exercise_onion(
        &self,
        root: &Path,
        ingress: &RemoteIngress,
        gateway: &TestNode,
        phone: &TestNode,
        model: &mut LoopbackModel,
    ) -> TestResult {
        let intake = ingress.intake();
        let onion = OnionServer::launch_verified(
            OnionServerConfig::new(root.join("server-state"), root.join("server-cache")),
            |_| {},
            move |stream| {
                let intake = intake.clone();
                async move {
                    let _ = intake.serve_onion(stream, TOR_STEP).await;
                }
            },
        )
        .await?;
        let result = async {
            if !onion.wait_reachable(TOR_BOOTSTRAP).await {
                return Err("fixture Client Onion never became reachable".into());
            }
            let key = gateway
                .identity
                .public_key
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let profile = ConnectionProfile::from_json(
                &json!({
                    "version": 1, "label": "Owner profile fixture",
                    "server_node_id": gateway.id, "server_public_key_hex": key,
                    "onion": onion.locator().to_string(),
                })
                .to_string(),
            )?;
            let client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
                root.join("client-state"),
                root.join("client-cache"),
            ))?);
            let verifier = Arc::new(TranscriptWrappedVerifier::new(pinned(&gateway.identity)?));
            let connector = OnionConnector::with_client(phone.local.clone(), verifier, client)
                .with_budgets(OnionConnectBudgets {
                    bootstrap: TOR_BOOTSTRAP,
                    dial: TOR_STEP,
                    node_handshake: TOR_STEP,
                });
            Box::pin(self.exercise_conversation(&connector, &profile, model)).await
        }
        .await;
        onion.stop_and_join().await;
        result
    }

    fn replace_provider(&self, from: SocketAddr, to: SocketAddr) -> TestResult<fs::File> {
        let path = self
            .profile
            .join("providers")
            .join(format!("{PROVIDER}.toml"));
        let previous = fs::File::open(&path)?;
        let original = std::io::read_to_string(&previous)?;
        let changed = original.replace(&from.to_string(), &to.to_string());
        assert_ne!(original, changed);
        let temp = path.with_extension("tmp");
        fs::write(&temp, changed)?;
        fs::rename(temp, path)?;
        Ok(previous)
    }

    async fn reject_reply_after_provider_rollback(
        &self,
        selection: &AssistantPresentationConnection,
        conversation: &mut AssistantConversationConnection,
        model: &mut LoopbackModel,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        let mut other = LoopbackModel::start().await?;
        let revision = self.first.config_revision;
        let limit = NonZeroU16::new(2).ok_or("invalid history page size")?;
        let initial = conversation
            .history(self.instance, revision, None, limit, cancel)
            .await?;
        assert!(initial.can_submit && initial.history.messages.is_empty());
        let intent = conversation.prepare_submit(self.instance, revision, ROLLBACK_TEXT)?;
        let (release, pause) = oneshot::channel();
        let previous = model
            .reply_gate
            .lock()
            .map_err(|_| "fixture reply gate poisoned")?
            .replace(ModelReply::Paused(pause));
        assert!(previous.is_none());

        // The real HTTP request has passed admission. Keep the answer blocked
        // until a new slot serves the original destination at the same revision.
        let rollback = async {
            let request = tokio::time::timeout(TOR_STEP, model.requests.recv())
                .await?
                .ok_or("missing request before provider rollback")?;
            assert_eq!(request["model"], MODEL);
            assert!(request["messages"].to_string().contains(ROLLBACK_TEXT));
            // Pin A's inode until both renames finish. Restoring identical
            // bytes must leave the original guard stale even on coarse clocks.
            let original = self.replace_provider(model.address, other.address)?;
            let offline = selection.presentation(self.instance, cancel).await?;
            assert_eq!(offline.config_revision, revision);
            assert_eq!(offline.availability, AssistantAvailability::Offline);
            self.replace_provider(other.address, model.address)?;
            drop(original);
            tokio::time::timeout(TOR_STEP, async {
                loop {
                    let current = selection.presentation(self.instance, cancel).await?;
                    assert_eq!(current.config_revision, revision);
                    if current.availability == AssistantAvailability::Available {
                        return Ok::<(), PortError>(());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await??;
            assert!(self.catalog.read_for_coordinator(self.instance)?.as_ref() == Some(self.first));
            release.send(()).map_err(|_| "model response gate closed")?;
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        };
        let (outcome, rolled_back) =
            tokio::join!(conversation.submit_prepared(intent, cancel), rollback);
        rolled_back?;
        assert!(matches!(outcome?, AssistantSubmitOutcome::RefreshRequired));
        let page = conversation
            .history(self.instance, revision, None, limit, cancel)
            .await?;
        assert!(page.can_submit);
        let [last] = page.history.messages.as_slice() else {
            return Err("missing user message after provider rollback".into());
        };
        assert_eq!(last.role, AssistantHistoryRole::User);
        assert_eq!(last.text, ROLLBACK_TEXT);
        for endpoint in [model, &mut other] {
            assert!(matches!(
                endpoint.requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
        Ok(())
    }

    async fn exercise_conversation(
        &self,
        connector: &OnionConnector,
        profile: &ConnectionProfile,
        model: &mut LoopbackModel,
    ) -> TestResult {
        let cancel = ConnectCancellation::new();
        let selection = connector
            .connect_assistant_presentation(profile, &cancel)
            .await?;
        Box::pin(self.siblings.discover(&selection, self.first, &cancel)).await?;
        let a = discover_and_open(&selection, self.instance, self.first, &cancel).await?;
        assert!(a.availability == AssistantAvailability::Available);
        let mut old = connector
            .connect_assistant_conversation(profile, &cancel)
            .await?;
        Box::pin(self.reject_reply_after_provider_rollback(&selection, &mut old, model, &cancel))
            .await?;
        let scope = selection.receipt_recovery_scope()?;
        drop(selection);
        // Retain only what a handset can persist before dispatch. The original
        // reply below supplies independent expected IDs for the lookup.
        let intent = old.prepare_submit(&a.instance, a.config_revision, FIRST_TEXT)?;
        let checkpoint = intent.receipt_handle().encode_recovery_checkpoint(
            &a.instance,
            a.config_revision,
            scope.binding_digest(),
        )?;
        let AssistantSubmitOutcome::Completed {
            user_message,
            assistant_message,
        } = old.submit_prepared(intent, &cancel).await?
        else {
            return Err("model A did not complete".into());
        };
        let request = next_request(&mut model.requests).await?;
        assert_eq!(request["model"], MODEL);
        assert!(request["messages"].to_string().contains(FIRST_TEXT));
        let limit = NonZeroU16::new(5).ok_or("invalid history page size")?;
        let before = old
            .history(&a.instance, a.config_revision, None, limit, &cancel)
            .await?;
        assert!(before.can_submit);
        let [prior, user, reply] = before.history.messages.as_slice() else {
            return Err("missing initial turn".into());
        };
        assert_eq!(prior.text, ROLLBACK_TEXT);
        assert_eq!(user.id, user_message);
        assert_eq!(reply.id, assistant_message);
        let stale = old.prepare_submit(&a.instance, a.config_revision, "Stale A request")?;

        let status = connector
            .connect_assistant_submit_status(profile, &cancel)
            .await?;
        let saved = scope.restore(&a.instance, a.config_revision, &checkpoint)?;
        assert!(matches!(
            status.lookup_receipt(&a.instance, a.config_revision, &saved, &cancel).await?,
            AssistantSubmitStatus::Completed { user_message: u, assistant_message: r }
                if u == user_message && r == assistant_message
        ));
        assert!(!saved.has_owner_work_reference());

        // Recreate an unresolved checkpoint. The same read channel must now
        // reject A, even though it just confirmed this pair before the change.
        let pending = scope.restore(&a.instance, a.config_revision, &checkpoint)?;
        let second = self.follow_second().await?;
        assert!(matches!(
            status
                .lookup_receipt(&a.instance, a.config_revision, &pending, &cancel)
                .await,
            Err(PortError::Denied(_) | PortError::NotFound | PortError::Revoked)
        ));
        assert!(!pending.is_recoverable() && !pending.has_owner_work_reference());
        drop(status);
        assert!(matches!(
            old.submit_prepared(stale, &cancel).await?,
            AssistantSubmitOutcome::RefreshRequired,
        ));
        assert!(matches!(
            model.requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        drop(old);

        let selection = connector
            .connect_assistant_presentation(profile, &cancel)
            .await?;
        let b = discover_and_open(&selection, self.instance, &second, &cancel).await?;
        assert!(b.availability == AssistantAvailability::Available);
        assert!(a.instance == b.instance && a.definition == b.definition);
        assert_eq!(a.config_revision.checked_add(1), Some(b.config_revision));
        let current_scope = selection.receipt_recovery_scope()?;
        assert!(current_scope.binding_digest() == scope.binding_digest());
        assert!(matches!(
            current_scope.restore(&b.instance, b.config_revision, &checkpoint),
            Err(PortError::Denied(_))
        ));
        drop(selection);
        let mut current = connector
            .connect_assistant_conversation(profile, &cancel)
            .await?;
        let after = current
            .history(&b.instance, b.config_revision, None, limit, &cancel)
            .await?;
        assert!(after.can_submit);
        assert!(after.history.messages == before.history.messages);
        assert!(matches!(
            current
                .submit(&b.instance, b.config_revision, SECOND_TEXT, &cancel)
                .await?,
            AssistantSubmitOutcome::Completed { .. },
        ));
        let request = next_request(&mut model.requests).await?;
        assert_eq!(request["model"], SECOND);
        let messages = request["messages"].to_string();
        assert!(messages.contains(FIRST_TEXT) && messages.contains(SECOND_TEXT));
        assert!(!messages.contains("Stale A request"));

        // Obtain the proof while B is approved. Change only the destination,
        // keeping the exact provider ID, model ID and still-current device.
        let page = current
            .history(&b.instance, b.config_revision, None, limit, &cancel)
            .await?;
        assert!(page.can_submit);
        assert_eq!(page.history.messages.len(), 5);
        let held =
            current.prepare_submit(&b.instance, b.config_revision, "Unreviewed destination")?;
        let mut other = LoopbackModel::start().await?;
        self.replace_provider(model.address, other.address)?;
        assert!(matches!(
            current.submit_prepared(held, &cancel).await?,
            AssistantSubmitOutcome::RefreshRequired,
        ));
        for endpoint in [model, &mut other] {
            assert!(matches!(
                endpoint.requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
        assert!(self.catalog.read_for_coordinator(self.instance)?.as_ref() == Some(&second));
        Ok(())
    }
}
