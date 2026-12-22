//! Real owner CLI parsing, actual per-space disclosure and Persona policy,
//! mounted gateway writer, loopback HTTP and two independent inbox readers.

use clap::Parser as _;
use harw_session_host::SessionHost;
use jiff::tz::TimeZone;

use super::*;

mod remote;

pub(super) const OPENING: &str = "How did your first pencil sketch turn out?";
const REMEMBERED: &str = "I planned to try drawing a lighthouse in pencil.";
const PHONE: &str = "opening-phone";
const PEER: &str = "opening-peer";
const INSTANCE: &str = "recall-fixture-uia";

async fn command(home: &Path, device: &str, action: &[&str]) -> TestResult<Value> {
    let argv: Vec<String> = [
        "harw",
        "--home",
        home.to_str().ok_or("invalid fixture home")?,
        "uia",
        "outreach",
        "--device",
        device,
        "--instance",
        INSTANCE,
    ]
    .into_iter()
    .chain(action.iter().copied())
    .map(str::to_owned)
    .collect();
    tokio::task::spawn_blocking(move || -> TestResult<Value> {
        let cli = crate::cli::Cli::try_parse_from(argv)?;
        let Some(crate::cli::Command::Uia {
            action: crate::cli::UiaAction::Outreach(args),
        }) = cli.command
        else {
            return Err("wrong outreach command".into());
        };
        Ok(crate::personal_uia_outreach::execute(&cli.global, args)?)
    })
    .await?
}

fn mutate(home: &Path, id: &str, action: &[&str], body: &str) -> TestResult {
    let mut args = vec!["spaces", "--mutation-id", id];
    args.extend_from_slice(action);
    let review = owner_recall::command(home, PHONE, INSTANCE, &args, body, None)?;
    let token = review["confirmation"]
        .as_str()
        .ok_or("missing space review")?;
    let receipt = owner_recall::command(home, PHONE, INSTANCE, &args, body, Some(token))?;
    assert_eq!(receipt["state"], "applied");
    Ok(())
}

async fn authorize(home: &Path, phone: &NodeId, deadline: &str) -> TestResult {
    let grant = [
        "grant",
        "--expires-at",
        deadline,
        "--allow-canonical-readership",
    ];
    let preview = persona::owner_cli(home, phone, &grant).await?;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing Persona review")?;
    let args = [grant.as_slice(), &["--confirm", token]].concat();
    assert_eq!(
        persona::owner_cli(home, phone, &args).await?["state"],
        "applied"
    );
    let home = home.to_owned();
    let deadline = deadline.to_owned();
    tokio::task::spawn_blocking(move || -> TestResult {
        mutate(&home, "create", &["create", "--space", "ideas"], "")?;
        mutate(
            &home,
            "select",
            &[
                "select",
                "--read",
                "ideas",
                "--write",
                "ideas",
                "--expected-revision",
                "0",
            ],
            "",
        )?;
        mutate(
            &home,
            "allow-write",
            &[
                "grant",
                "--right",
                "write",
                "--space",
                "ideas",
                "--expires-at",
                &deadline,
            ],
            "",
        )?;
        mutate(
            &home,
            "write",
            &[
                "write",
                "--space",
                "ideas",
                "--fact",
                "sketch",
                "--expected-revision",
                "0",
            ],
            REMEMBERED,
        )?;
        mutate(
            &home,
            "allow-read",
            &[
                "grant",
                "--right",
                "read",
                "--space",
                "ideas",
                "--fact",
                "sketch",
                "--expires-at",
                &deadline,
            ],
            "",
        )?;
        mutate(
            &home,
            "allow-contact",
            &[
                "grant",
                "--right",
                "outreach",
                "--space",
                "ideas",
                "--fact",
                "sketch",
                "--expires-at",
                &deadline,
                "--allow-canonical-readership",
                "--allow-background",
            ],
            "",
        )
    })
    .await?
}

async fn tick(
    home: &Path,
    remote: &Path,
    host: &SessionHost,
    instance: &AssistantInstanceRef,
) -> TestResult {
    let home = home.to_owned();
    let remote = remote.to_owned();
    let host = host.clone();
    let instance = instance.clone();
    tokio::task::spawn_blocking(move || {
        crate::personal_uia_outreach::tick(&home, &host, &remote, &[instance])
    })
    .await??;
    Ok(())
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Intervention {
    None,
    Mute,
    Withdraw,
    Pause,
    Stop,
    Revoke,
    RemoteRestrict,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_approved_opening_needs_no_connected_client_and_a_late_response_cannot_override_controls()
-> TestResult {
    for intervention in [
        Intervention::None,
        Intervention::Mute,
        Intervention::Withdraw,
        Intervention::Pause,
        Intervention::Stop,
        Intervention::Revoke,
        Intervention::RemoteRestrict,
    ] {
        tokio::time::timeout(Duration::from_secs(60), Box::pin(exercise(intervention))).await??;
    }
    Ok(())
}

async fn exercise(intervention: Intervention) -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    let mut mock = LoopbackModel::start().await?;
    write_model_profile(&home, &profile, mock.address)?;
    let gateway = wrapped_node("opening-gateway", 40)?;
    let phone = wrapped_node(PHONE, 41)?;
    let peer = wrapped_node(PEER, 42)?;
    let tenant = TenantId::try_from_str("opening-tenant")?;
    let device = DeviceId::try_from_str(PHONE)?;
    let second = DeviceId::try_from_str(PEER)?;
    let mut config = RemoteServeConfig::new(
        &profile.join(crate::session_serve::STATE_DIR_NAME),
        &home,
        &profile,
    );
    let remote = config.remote_dir();
    private_dir(&remote)?;
    let (pins, text) = enroll_devices_with_policy(
        &remote,
        &tenant,
        &[
            (&phone, device.clone(), OWNER, 1),
            (&peer, second.clone(), OWNER, 2),
        ],
        intervention == Intervention::RemoteRestrict,
    )?;
    config.peer_pins_digest = Some(*blake3::hash(text.as_bytes()).as_bytes());
    let _socket = persona::owner_socket(&home, &gateway)?;
    let state = remote.join(STORE);
    for path in [
        &state,
        &state.join("catalog"),
        &state.join("grants"),
        &state.join("transcripts"),
    ] {
        private_dir(path)?;
    }
    let (_, record) = publish_catalog(&home, &profile, &state, &gateway, &tenant)?;
    fixture_key(
        &remote.join(CONFIG_FILE),
        &serde_json::to_vec(&Config {
            version: 1,
            owner: record.instance.scope.clone(),
            instance: record.instance.instance_id.clone(),
        })?,
    )?;
    let ingress = Box::pin(start_remote_composed(
        &config,
        None,
        Arc::new(NoopDriver),
        None,
        gateway.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(pins)),
        Some(TcpListener::bind("127.0.0.1:0").await?),
    ))
    .await?;
    let result: TestResult = async {
        let instance = AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: gateway.id.clone(),
                key_fingerprint: record.coordinator_key,
                epoch: RecordStore::new(&remote.join("host")).durable_epoch()?,
            },
        };
        let registry = Arc::new(Registry::open(remote.clone())?);
        let grants = PersonalUiaGrantStore::from_directory(
            open_private(&state.join("grants"))?,
            instance.clone(),
            registry.clone(),
        )?;
        let now = Timestamp::now();
        for id in [&device, &second] {
            grants.grant(
                &registry.owner_provisioning_membership(id)?,
                None,
                now.checked_add(SignedDuration::from_secs(3600))?,
                &[
                    AssistantCapability::Discover,
                    AssistantCapability::ReadConversation,
                    AssistantCapability::SendMessage,
                ],
            )?;
        }
        let deadline = now
            .checked_add(SignedDuration::from_secs(1200))?
            .to_string();
        authorize(&home, &phone.id, &deadline).await?;
        assert_eq!(command(&home, PHONE, &["status"]).await?["enabled"], false);
        tick(&home, &remote, &ingress.host, &instance).await?;
        assert!(matches!(
            mock.requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let hour = TimeZone::UTC.to_datetime(now).time().hour();
        let start = format!("{:02}:00", (hour + 5) % 24);
        let end = format!("{:02}:00", (hour + 8) % 24);
        let enable = [
            "enable",
            "--space",
            "ideas",
            "--fact",
            "sketch",
            "--time-zone",
            "UTC",
            "--quiet-from",
            &start,
            "--quiet-until",
            &end,
            "--expires-at",
            &deadline,
            "--low-risk",
            "--allow-canonical-readership",
        ];
        let review = command(&home, PHONE, &enable).await?;
        assert_eq!(review["state"], "preview");
        let token = review["confirmation"]
            .as_str()
            .ok_or("missing contact review")?;
        let apply = [enable.as_slice(), &["--confirm", token]].concat();
        assert!(command(&home, PEER, &apply).await.is_err());
        assert_eq!(command(&home, PHONE, &apply).await?["state"], "enabled");
        assert!(command(&home, PHONE, &apply).await.is_err());
        let ledger = state.join("outreach-v1.sealed");
        let queued = std::fs::read(&ledger)?;
        let (release, wait) = oneshot::channel();
        *mock.reply_gate.lock().map_err(|_| "reply gate")? = Some(ModelReply::Opening(wait));
        let hold_response = async {
            let payload = next_request(&mut mock.requests).await?;
            assert!(payload.get("tools").is_none());
            let messages = payload["messages"].as_array().ok_or("no HTTP input")?;
            assert_eq!(messages.len(), 2);
            assert_eq!(messages[0]["role"], "system");
            assert!(!messages[0]["content"].to_string().contains(REMEMBERED));
            let data: Value = serde_json::from_str(messages[1]["content"].as_str().ok_or("data")?)?;
            assert_eq!(data["origin"], "approved_personal_interaction");
            assert_eq!(data["remembered_topic"], REMEMBERED);
            assert_eq!(data["persona"]["name"], persona::PERSONA_NAME);
            match intervention {
                Intervention::None => {}
                Intervention::Mute => {
                    command(
                        &home,
                        PEER,
                        &["mute", "--space", "ideas", "--fact", "sketch"],
                    )
                    .await?;
                }
                Intervention::Withdraw => {
                    let occurrence = review["occurrence"].as_str().ok_or("missing occurrence")?;
                    command(&home, PEER, &["withdraw", "--occurrence", occurrence]).await?;
                }
                Intervention::Pause => {
                    command(&home, PEER, &["pause", "--until", &deadline]).await?;
                }
                Intervention::Stop => {
                    command(&home, PEER, &["off"]).await?;
                }
                Intervention::RemoteRestrict => remote::restrict(&home).await?,
                Intervention::Revoke => {
                    grants.revoke(&device, NonZeroU64::MIN)?;
                }
            }
            release.send(()).map_err(|_| "model response dropped")?;
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        };
        let (outcome, observation) = tokio::join!(
            tick(&home, &remote, &ingress.host, &instance),
            hold_response,
        );
        observation?;
        if intervention == Intervention::None {
            outcome?;
        }
        tick(&home, &remote, &ingress.host, &instance).await?;
        assert!(matches!(
            mock.requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let transcripts = TranscriptStore::new(&state.join("transcripts"));
        let head = harw_session_store::head(&transcripts, &record.canonical_session)?;
        if intervention == Intervention::None {
            // Restore an older authenticated snapshot without a publication
            // intent. History blocks redelivery, but it cannot supply the
            // missing provenance for this inbox or a fresh disclosure.
            let published = std::fs::read(&ledger)?;
            std::fs::write(&ledger, queued)?;
            for _ in 0..2 {
                tick(&home, &remote, &ingress.host, &instance).await?;
                let status = command(&home, PHONE, &["status"]).await?;
                assert_eq!(
                    status["openings"][0]["outcome"],
                    json!({"state": "suppressed", "reason": "already_published"})
                );
                assert_eq!(
                    command(&home, PHONE, &["inbox"]).await?["events"],
                    json!([])
                );
            }
            std::fs::write(&ledger, published)?;
            crate::personal_uia_outreach::simulate_receipt_loss(
                &open_private(&state)?,
                &record,
                instance.coordinator.epoch,
            )?;
            for _ in 0..3 {
                tick(&home, &remote, &ingress.host, &instance).await?;
                assert_eq!(
                    harw_session_store::head(&transcripts, &record.canonical_session)?
                        .next_sequence,
                    1
                );
            }
            assert!(matches!(
                mock.requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
        let first = command(&home, PEER, &["inbox"]).await?;
        let sibling = command(&home, PHONE, &["inbox"]).await;
        if intervention == Intervention::Revoke {
            assert!(sibling.is_err());
        } else {
            assert_eq!(first, sibling?);
        }
        if intervention != Intervention::None {
            assert_eq!(head.next_sequence, 0);
            assert_eq!(first["events"], json!([]));
        } else {
            assert_eq!(head.next_sequence, 1);
            let event = first["events"][0]["event"]
                .as_str()
                .ok_or("missing event")?;
            assert_eq!(first["events"][0]["message"], OPENING);
            let why = ["why", "--event", event];
            assert_eq!(
                command(&home, PHONE, &why).await?["topic"]["fact"],
                "sketch"
            );
            assert!(command(&home, PEER, &why).await?["topic"].is_null());
            command(&home, PHONE, &["ack", "--event", event, "--read"]).await?;
            let later = command(&home, PEER, &["inbox"]).await?;
            assert!(later["events"][0]["delivery"]["read_at"].is_string());
            assert!(later["events"][0]["delivery"]["device_delivery"].is_null());
            assert_eq!(
                command(&home, PEER, &["inbox", "--after", event]).await?["events"],
                json!([])
            );
            // The original device is now revoked. A remaining reader can
            // recover a lost publication receipt without source access.
            crate::personal_uia_outreach::simulate_receipt_loss(
                &open_private(&state)?,
                &record,
                instance.coordinator.epoch,
            )?;
            grants.revoke(&device, NonZeroU64::MIN)?;
            assert!(command(&home, PHONE, &["inbox"]).await.is_err());
            assert_eq!(command(&home, PEER, &["inbox"]).await?, first);
            assert!(command(&home, PEER, &why).await?["topic"].is_null());
            for _ in 0..2 {
                tick(&home, &remote, &ingress.host, &instance).await?;
                assert_eq!(command(&home, PEER, &["inbox"]).await?, first);
            }
            assert_eq!(
                harw_session_store::head(&transcripts, &record.canonical_session)?.next_sequence,
                1
            );
            assert!(matches!(
                mock.requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));

            // A ledger entry alone is not a conversation. Keep the same
            // event ID, byte length, sequence and time but change the body.
            let path = transcripts.transcript_path(&record.canonical_session)?;
            let original = std::fs::read_to_string(&path)?;
            let substituted = original.replace(OPENING, &"x".repeat(OPENING.len()));
            assert_ne!(original, substituted);
            std::fs::write(&path, substituted)?;
            assert!(command(&home, PEER, &["inbox"]).await.is_err());
            assert!(command(&home, PEER, &why).await.is_err());
            assert!(
                command(&home, PEER, &["ack", "--event", event, "--read"])
                    .await
                    .is_err()
            );
            std::fs::write(&path, original)?;
            assert_eq!(command(&home, PEER, &["inbox"]).await?, first);
        }
        Ok(())
    }
    .await;
    ingress.shutdown().await;
    result
}
