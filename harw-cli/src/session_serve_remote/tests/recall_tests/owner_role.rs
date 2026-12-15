//! An enrolled phone changes only the UIA role through the real session port.

use clap::Parser as _;
use harw_protocol::{
    ClientCaps,
    session_wire::{CommandEffect, CommandRunParams, StepUpConfirmParams, features},
};
use harw_session_host::stepup::{STEPUP_NONCE_BYTES, stepup_hash};

use super::*;

const PROVIDER_B: &str = "fixture-owner-provider-b";
const MODEL_B: &str = "fixture-owner-model-b";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_owner_uia_stepup_reconciles_and_rechecks_live_approval() -> TestResult {
    tokio::time::timeout(Duration::from_secs(30), Box::pin(run())).await?
}

async fn run() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    if profile != home.join("profiles/default") {
        return Err("owner role fixture needs the default profile".into());
    }
    let mut a = LoopbackModel::start().await?;
    let mut b = LoopbackModel::start().await?;
    write_model_profile(&home, &profile, a.address)?;
    fs::write(
        profile.join("providers").join(format!("{PROVIDER_B}.toml")),
        format!(
            "name = {PROVIDER_B:?}\napi = \"openai-chat\"\nbase_url = \"http://{}/v1\"\nauth_header = \"none\"\n",
            b.address
        ),
    )?;
    fs::write(
        profile.join("models").join(format!("{MODEL_B}.toml")),
        format!("id = {MODEL_B:?}\nprovider = {PROVIDER_B:?}\ncontext_window = 32768\n"),
    )?;

    let gateway = wrapped_node("role-gateway", 40)?;
    let phone = wrapped_node("role-phone", 41)?;
    let peer = wrapped_node("role-other-phone", 42)?;
    let tenant = TenantId::try_from_str("role-tenant")?;
    let device = DeviceId::try_from_str("role-owner")?;
    let other = DeviceId::try_from_str("role-other-owner")?;
    let mut serve = RemoteServeConfig::new(
        &profile.join(crate::session_serve::STATE_DIR_NAME),
        &home,
        &profile,
    );
    shared_profile::seed(&mut serve, &tenant).await?;
    serve.tier = PermissionTier::Maintainer;
    serve.uia_model_owner = Some(device.clone());
    // Confirmation itself must recheck the device before the next periodic scan.
    serve.revocation_poll = Duration::from_secs(60);
    let remote = serve.remote_dir();
    private_dir(&remote)?;
    let (pins, text) = enroll_devices(
        &remote,
        &tenant,
        &[
            (&phone, device.clone(), OWNER, 1),
            (&peer, other.clone(), OWNER, 2),
        ],
    )?;
    serve.peer_pins_digest = Some(*blake3::hash(text.as_bytes()).as_bytes());
    set_approval(&remote, &device, true)?;
    set_approval(&remote, &other, true)?;

    let _socket = persona::owner_socket(&home, &gateway)?;
    let created =
        crate::personal_uia_provision::provision_fixture(&home, &device, DEFINITION).await?;
    approve_destinations(&home, &device, &created.instance.instance_id).await?;
    let catalog = PersonalUiaCatalog::open(&remote.join(STORE).join("catalog"))?;
    let first = catalog.read(&created.instance)?.ok_or("missing UIA")?;
    let route = first.model_route.as_ref().ok_or("missing initial route")?;
    assert_eq!(route.provider.as_str(), PROVIDER);
    assert_eq!(route.model.as_str(), MODEL);
    let policy = first
        .profile_policy
        .as_ref()
        .ok_or("missing follow policy")?;
    assert_eq!(policy.owner_device, device);
    assert_eq!(policy.destinations.len(), 2);

    let ingress = Box::pin(start_remote_ingress(
        &serve,
        Arc::new(harw_core::RecordingModelProvider::new()),
        gateway.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(pins)),
        Some(TcpListener::bind("127.0.0.1:0").await?),
    ))
    .await?;
    let result = async {
        assert!(ingress.host.persistent_uia_history_available());
        let addr = ingress.addr().ok_or("missing loopback address")?;
        let epoch = RecordStore::new(&remote.join("host")).durable_epoch()?;
        let config_path = profile.join("config.toml");
        let before = fs::read(&config_path)?;

        // Same user, tenant, Owner tier and approve opt-in, different device.
        let sibling = mobile_session(addr, &gateway, &peer).await?;
        let hello = sibling.connection().hello_ack();
        assert_eq!(hello.granted, ClientCaps::ALL);
        assert!(!hello.supports_uia_models_stepup());
        let refused = sibling
            .command_run(select("peer", PROVIDER_B, MODEL_B))
            .await?;
        assert!(!refused.ok && refused.stepup.is_none());
        drop(sibling);

        let port = mobile_session(addr, &gateway, &phone).await?;
        let hello = port.connection().hello_ack();
        assert_eq!(hello.host_epoch, epoch.get());
        assert_eq!(hello.granted, ClientCaps::ALL);
        assert!(hello.supports_uia_models_stepup());
        assert!(!hello.features.iter().any(|name| name == features::STEPUP));

        let confirm = stage(&port, "to-b", (PROVIDER, MODEL), (PROVIDER_B, MODEL_B)).await?;
        assert_eq!(fs::read(&config_path)?, before);
        assert!(catalog.read(&created.instance)?.as_ref() == Some(&first));
        let committed = port.stepup_confirm(confirm).await?;
        assert!(committed.ok && committed.stepup.is_none());
        assert_eq!(committed.effect, CommandEffect::NextSession);
        let data = committed.data.ok_or("missing change result")?;
        assert_eq!(data["persisted"], true);
        assert_eq!(data["role"], "uia");
        assert_eq!(data["provider"], PROVIDER_B);
        assert_eq!(data["model"], MODEL_B);
        let config = harw_config::discover_config(&[home.clone(), profile.clone()])?;
        assert_eq!(config.harness.uia_provider.as_deref(), Some(PROVIDER_B));
        assert_eq!(config.harness.uia_model.as_deref(), Some(MODEL_B));
        assert_eq!(config.harness.default_provider.as_deref(), Some(PROVIDER));
        assert_eq!(config.harness.default_model.as_deref(), Some(MODEL));

        // No restart, catalog writes or manual refresh from the test.
        let second = wait_for_second(&catalog, &first).await?;

        let saved = fs::read(&config_path)?;
        let pending = stage(&port, "to-a", (PROVIDER_B, MODEL_B), (PROVIDER, MODEL)).await?;
        set_approval(&remote, &device, false)?;
        assert!(matches!(
            port.stepup_confirm(pending).await,
            Err(PortError::Denied(_) | PortError::Revoked)
        ));
        drop(port);
        let fresh = mobile_session(addr, &gateway, &phone).await?;
        let hello = fresh.connection().hello_ack();
        assert!(!hello.granted.approve);
        assert!(!hello.supports_uia_models_stepup());
        assert_eq!(fs::read(&config_path)?, saved);
        assert!(catalog.read(&created.instance)?.as_ref() == Some(&second));
        assert_eq!(
            RecordStore::new(&remote.join("host")).durable_epoch()?,
            epoch
        );
        for endpoint in [&mut a, &mut b] {
            assert!(matches!(
                endpoint.requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }
    .await;
    ingress.shutdown().await;
    result
}

async fn wait_for_second(
    catalog: &PersonalUiaCatalog,
    first: &PersonalUiaRecord,
) -> TestResult<PersonalUiaRecord> {
    let mut expected = (*first).clone();
    expected.config_revision = first
        .config_revision
        .checked_add(1)
        .ok_or("revision exhausted")?;
    expected.model_route = Some(PersonalUiaModelRoute {
        provider: ProviderId::try_from_str(PROVIDER_B)?,
        model: ModelId::try_from_str(MODEL_B)?,
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let row = catalog.read(&first.instance)?.ok_or("UIA disappeared")?;
            if row != *first {
                assert!(row == expected);
                return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(row);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?
}

fn set_approval(remote: &Path, device: &DeviceId, enabled: bool) -> TestResult {
    let registry = DeviceRegistry::new(remote);
    let _policy = registry.lock_policy_for_write()?;
    let mut records = registry.records()?;
    let record = records
        .iter_mut()
        .find(|row| &row.device == device)
        .ok_or("missing enrolled phone")?;
    assert_ne!(record.approve_optin, enabled);
    record.approve_optin = enabled;
    let rows = records.iter().map(DeviceRecord::render).collect::<Vec<_>>();
    let temp = remote.join("node-devices.new");
    fixture_key(&temp, format!("{}\n", rows.join("\n")).as_bytes())?;
    fs::rename(temp, remote.join("node-devices.conf"))?;
    Ok(())
}

async fn approve_destinations(
    home: &Path,
    device: &DeviceId,
    instance: &AssistantInstanceId,
) -> TestResult {
    let home = home.to_path_buf();
    let device = device.clone();
    let instance = instance.clone();
    tokio::task::spawn_blocking(move || -> TestResult {
        let cli = crate::cli::Cli::try_parse_from([
            "harw",
            "--home",
            home.to_str().ok_or("invalid fixture home")?,
            "uia",
            "configure-personal-model",
            "--device",
            device.as_str(),
            "--instance",
            instance.as_str(),
            "--follow-profile",
            "--allow-profile-provider",
            PROVIDER_B,
        ])?;
        let Some(crate::cli::Command::Uia {
            action:
                crate::cli::UiaAction::ConfigurePersonalModel {
                    device,
                    instance,
                    selection,
                    ..
                },
        }) = cli.command
        else {
            return Err("wrong Owner command".into());
        };
        let configure = |token: Option<&str>| {
            crate::personal_uia_model::configure(
                &cli.global,
                &device,
                instance.as_deref(),
                &selection,
                token,
            )
        };
        let (_, preview) = configure(None)?;
        let token = preview["confirmation"]
            .as_str()
            .ok_or("missing confirmation")?;
        let (_, applied) = configure(Some(token))?;
        assert_eq!(applied["state"], "applied");
        Ok(())
    })
    .await?
}

async fn mobile_session(
    addr: SocketAddr,
    gateway: &TestNode,
    phone: &TestNode,
) -> TestResult<RemotePort> {
    let mut options = ConnectOptions::new("mobile owner").with_uia_models_stepup();
    options.requested_caps = Some(ClientCaps::ALL);
    let connection = connect_node(
        NodeEndpoint {
            addr,
            expected_node: gateway.id.clone(),
        },
        &phone.local,
        &TranscriptWrappedVerifier::new(pinned(&gateway.identity)?),
        options,
    )
    .await?;
    Ok(RemotePort::new(connection))
}

fn select(id: &str, provider: &str, model: &str) -> CommandRunParams {
    CommandRunParams {
        session_id: None,
        line: format!("/models set uia {provider}/{model}"),
        client_msg_id: id.to_owned(),
    }
}

async fn stage(
    port: &RemotePort,
    id: &str,
    (old_provider, old_model): (&str, &str),
    (provider, model): (&str, &str),
) -> TestResult<StepUpConfirmParams> {
    let expected = format!("models.set uia: {old_provider}/{old_model} -> {provider}/{model}");
    let result = port.command_run(select(id, provider, model)).await?;
    assert!(result.ok);
    assert_eq!(result.effect, CommandEffect::StepupRequired);
    let challenge = result.stepup.ok_or("missing UIA step-up")?;
    assert_eq!(challenge.action, "models.set");
    assert_eq!(challenge.target, "uia");
    assert_eq!(challenge.text.lines().next(), Some(expected.as_str()));
    let mut nonce = [0u8; STEPUP_NONCE_BYTES];
    assert_eq!(challenge.nonce.len(), 2 * nonce.len());
    for (i, byte) in nonce.iter_mut().enumerate() {
        let pair = challenge
            .nonce
            .get(2 * i..2 * i + 2)
            .ok_or("invalid nonce")?;
        *byte = u8::from_str_radix(pair, 16)?;
    }
    let hash = stepup_hash(&nonce, &challenge.text);
    assert_eq!(hash, challenge.hash);
    Ok(StepUpConfirmParams {
        stepup_id: challenge.stepup_id,
        hash,
    })
}
