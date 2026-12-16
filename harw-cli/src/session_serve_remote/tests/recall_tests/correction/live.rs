//! Two named UIAs share one device and a synthetic model. Only a completed
//! turn in the selected conversation can back its Owner's memory correction.

use harwness_sdk as sdk;

use super::*;
use crate::{personal_uia_grant::Target, personal_uia_provision::provision_fixture};

const PHONE: &str = "correction-phone";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor for production Client Onion admission"]
async fn live_onion_owner_reviewed_correction_survives_restart_and_replay() -> TestResult {
    tokio::time::timeout(Duration::from_secs(720), Box::pin(run(true))).await?
}

async fn provision(home: &Path, remote: &Path, device: &DeviceId) -> TestResult<PersonalUiaRecord> {
    let mut record = provision_fixture(home, device, DEFINITION).await?;
    let previous = record.config_revision;
    record.config_revision = previous.checked_add(1).ok_or("missing next revision")?;
    record.model_route = Some(PersonalUiaModelRoute {
        provider: ProviderId::try_from_str(PROVIDER)?,
        model: ModelId::try_from_str(MODEL)?,
    });
    PersonalUiaCatalog::open(&remote.join(STORE).join("catalog"))?
        .compare_and_set(Some(previous), &record)?;
    Ok(record)
}

async fn grant_conversation(
    home: &Path,
    device: &DeviceId,
    record: &PersonalUiaRecord,
) -> TestResult {
    let target = Target::open(home, device, Some(record.instance.instance_id.as_str())).await?;
    target.apply_fixture_grant(
        Timestamp::now().checked_add(SignedDuration::from_secs(3600))?,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ],
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn correction_fixture_binds_both_instances_to_a_live_coordinator_before_review() -> TestResult
{
    tokio::time::timeout(Duration::from_secs(60), Box::pin(run(false))).await?
}

async fn run(live: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    if profile != home.join("profiles/default") {
        return Err("correction fixture requires the default profile".into());
    }
    let mut model = LoopbackModel::start().await?;
    write_model_profile(&home, &profile, model.address)?;
    let gateway = wrapped_node("correction-gateway", 40)?;
    let phone = node(PHONE, 41)?;
    let device = DeviceId::try_from_str(PHONE)?;
    let tenant = TenantId::try_from_str("correction-tenant")?;
    let mut serve = RemoteServeConfig::new(
        &profile.join(crate::session_serve::STATE_DIR_NAME),
        &home,
        &profile,
    );
    let remote = serve.remote_dir();
    private_dir(&remote)?;
    let (pins, text) = enroll_devices(&remote, &tenant, &[(&phone, device.clone(), OWNER, 1)])?;
    serve.peer_pins_digest = Some(*blake3::hash(text.as_bytes()).as_bytes());
    let _socket = persona::owner_socket(&home, &gateway)?;
    let primary = provision(&home, &remote, &device).await?;
    let sibling = provision(&home, &remote, &device).await?;
    assert_ne!(primary.canonical_session, sibling.canonical_session);

    let verifier = Arc::new(TranscriptWrappedVerifier::new(pins));
    let start = async || {
        start_remote_ingress(
            &serve,
            Arc::new(harw_core::RecordingModelProvider::new()),
            gateway.local.clone(),
            verifier.clone(),
            None,
        )
        .await
    };
    let initial = Box::pin(start()).await?;
    assert!(initial.host.persistent_uia_history_available());
    let epoch = initial.host.epoch();
    let intake = Arc::new(Mutex::new(Some(initial.intake())));
    let published = Arc::clone(&intake);
    let mut ingress = Some(initial);
    let result: TestResult = async {
        // A send grant requires the durable coordinator epoch created by
        // start_remote_ingress. Neither instance may be granted in advance.
        grant_conversation(&home, &device, &primary).await?;
        grant_conversation(&home, &device, &sibling).await?;
        if !live {
            let owner = Owner {
                home: &home,
                instance: primary.instance.instance_id.as_str(),
            };
            assert_eq!(owner.grant().await?["revision"], 1);
            let observed = owner.inspect().await?;
            assert_eq!(observed["revision"], 1);
            return Ok(());
        }
        let onion = OnionServer::launch_verified(
            OnionServerConfig::new(
                root.path().join("server-state"),
                root.path().join("server-cache"),
            ),
            |_| {},
            move |stream| {
                let current = published.lock().ok().and_then(|route| route.clone());
                async move {
                    if let Some(route) = current {
                        let _ = route.serve_onion(stream, TOR_STEP).await;
                    }
                }
            },
        )
        .await?;
        let exercise: TestResult = async {
            if !onion.wait_reachable(TOR_BOOTSTRAP).await {
                return Err("correction fixture Client Onion never became reachable".into());
            }
            let key = gateway
                .identity
                .public_key
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let server = sdk::ConnectionProfile::from_json(
                &json!({
                    "version": 1, "label": "Owner correction fixture",
                    "server_node_id": gateway.id, "server_public_key_hex": key,
                    "onion": onion.locator().to_string(),
                })
                .to_string(),
            )?;
            let client = cycle_admission::phone_client(root.path(), &server, &phone, "client")?;
            let owner = Owner {
                home: &home,
                instance: primary.instance.instance_id.as_str(),
            };
            let first = Box::pin(select(&client, &primary, epoch)).await?;
            let other = Box::pin(select(&client, &sibling, epoch)).await?;
            let reviewed = Box::pin(owner.review(&client, &first, &other, &mut model)).await?;
            drop((first, other));

            *intake.lock().map_err(|_| "fixture routing lock")? = None;
            ingress.take().ok_or("missing gateway")?.shutdown().await;
            ingress = Some(Box::pin(start()).await?);
            let host = ingress.as_ref().ok_or("missing restarted gateway")?;
            assert!(host.host.persistent_uia_history_available());
            assert!(host.host.epoch() > epoch);
            *intake.lock().map_err(|_| "fixture routing lock")? = Some(host.intake());
            let current = Box::pin(select(&client, &primary, host.host.epoch())).await?;
            let mut chat = client.open_conversation(&current).await?;
            Box::pin(owner.verify(reviewed, &mut chat, &mut model)).await
        }
        .await;
        onion.stop_and_join().await;
        exercise
    }
    .await;
    if let Some(host) = ingress {
        host.shutdown().await;
    }
    result
}

async fn select(
    client: &sdk::AssistantPresentationClient,
    record: &PersonalUiaRecord,
    epoch: u64,
) -> TestResult<sdk::PersonalUiaSelection> {
    let page = client.discover(&DiscoveryRequest::default()).await?;
    assert!(page.next.is_none() && page.entries.len() == 2);
    let row = page
        .entries
        .iter()
        .find(|row| row.instance.key == record.instance)
        .ok_or("missing authorized correction fixture UIA")?;
    assert_eq!(row.instance.coordinator.epoch.get(), epoch);
    assert_eq!(row.config_revision, record.config_revision);
    assert!(row.definition == record.definition);
    let mut selection = sdk::PersonalUiaSelection::default();
    selection.select(client.presentation(&row.instance).await?)?;
    Ok(selection)
}

struct Turn {
    text: String,
    source: sdk::AssistantOwnerWorkReference,
}

async fn send(
    chat: &mut sdk::AssistantConversation<'_>,
    model: &mut LoopbackModel,
    text: String,
) -> TestResult<Turn> {
    assert!(chat.page(None, NonZeroU16::MIN).await?.can_submit);
    let intent = chat.prepare_submit(&text)?;
    let receipt = intent.receipt_handle();
    assert!(receipt.export_owner_work_reference().is_err());
    let AssistantSubmitOutcome::Completed {
        user_message,
        assistant_message,
    } = chat.submit_prepared(intent).await?
    else {
        return Err("correction source did not complete".into());
    };
    let request = next_request(&mut model.requests).await?;
    assert_eq!(request["model"], MODEL);
    assert!(request["messages"].to_string().contains(&text));
    assert!(!request.to_string().contains("personal.recall"));
    assert!(!request.to_string().contains(OLD));
    let source = receipt.export_owner_work_reference()?;
    assert_eq!(source.user_message, user_message);
    assert_eq!(source.assistant_message, assistant_message);
    assert_eq!(source.text_digest, ContentDigest::of(text.as_bytes()));
    Ok(Turn { text, source })
}

async fn recall(
    chat: &mut sdk::AssistantConversation<'_>,
    model: &mut LoopbackModel,
    expected: &str,
    excluded: &str,
) -> TestResult {
    assert!(chat.page(None, NonZeroU16::MIN).await?.can_submit);
    let question = format!("/recall {FACT} Which time standard should I use?");
    assert!(matches!(
        chat.submit(&question).await?,
        AssistantSubmitOutcome::Completed { .. }
    ));
    let request = next_request(&mut model.requests).await?;
    assert_eq!(request["model"], MODEL);
    // The conversation can still contain the directive. Only the dedicated
    // data message establishes which fact was supplied by this recall.
    let messages = request["messages"].as_array().ok_or("missing messages")?;
    let mut facts = messages
        .iter()
        .filter(|m| m["content"].to_string().contains("personal.recall"));
    let fact = facts.next().ok_or("missing dedicated recall data")?;
    assert!(facts.next().is_none());
    assert_eq!(fact["role"], "user");
    let content = fact["content"].to_string();
    assert!(content.contains("trust=Data") && content.contains(expected));
    assert!(!content.contains(excluded));
    assert!(matches!(
        model.requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}

struct Owner<'a> {
    home: &'a Path,
    instance: &'a str,
}

struct Reviewed {
    turn: Turn,
    repeated: Turn,
    preview: Value,
    applied: Value,
    status: Value,
}

fn token(preview: &Value) -> TestResult<&str> {
    assert_eq!(preview["state"], "preview");
    Ok(preview["confirmation"]
        .as_str()
        .ok_or("missing Owner confirmation")?)
}

impl Owner<'_> {
    async fn command(&self, args: &[&str], text: &str, confirm: Option<&str>) -> TestResult<Value> {
        let home = self.home.to_owned();
        let instance = self.instance.to_owned();
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let text = text.to_owned();
        let confirm = confirm.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let args = args.iter().map(String::as_str).collect::<Vec<_>>();
            owner_recall::command(&home, PHONE, &instance, &args, &text, confirm.as_deref())
        })
        .await?
    }

    async fn grant(&self) -> TestResult<Value> {
        let expiry = Timestamp::now()
            .checked_add(SignedDuration::from_secs(1800))?
            .to_string();
        let args = [
            "grant",
            "--fact",
            FACT,
            "--expires-at",
            &expiry,
            "--allow-canonical-readership",
            "--allow-corrections",
        ];
        let preview = self.command(&args, OLD, None).await?;
        let grant = self.command(&args, OLD, Some(token(&preview)?)).await?;
        assert_eq!(grant["state"], "applied");
        assert_eq!(grant["instance"], self.instance);
        assert!(grant["correction_code"].is_string());
        Ok(grant)
    }

    async fn inspect(&self) -> TestResult<Value> {
        let row = self.command(&["inspect", "--fact", FACT], "", None).await?;
        assert_eq!(row["authorization"], "matches");
        assert_eq!(row["corrections_opted_in"], true);
        assert_eq!(row["device"], PHONE);
        assert_eq!(row["instance"], self.instance);
        Ok(row)
    }

    async fn correct(&self, turn: &Turn, confirm: Option<&str>) -> TestResult<Value> {
        let path = self.home.join("review.json");
        fs::write(&path, turn.source.encode_document()?)?;
        let args = [
            "correct",
            "--source",
            path.to_str().ok_or("invalid review path")?,
            "--allow-canonical-readership",
        ];
        self.command(&args, &turn.text, confirm).await
    }

    async fn review(
        &self,
        client: &sdk::AssistantPresentationClient,
        first: &sdk::PersonalUiaSelection,
        other: &sdk::PersonalUiaSelection,
        model: &mut LoopbackModel,
    ) -> TestResult<Reviewed> {
        let grant = self.grant().await?;
        assert_eq!(grant["revision"], 1);
        let code = grant["correction_code"].as_str().ok_or("missing code")?;
        let text = format!("/correct {FACT} {code} {NEW}");
        let mut sibling = client.open_conversation(other).await?;
        let foreign = send(&mut sibling, model, text.clone()).await?;
        drop(sibling);
        assert!(self.correct(&foreign, None).await.is_err());

        let mut chat = client.open_conversation(first).await?;
        let hypothetical = send(&mut chat, model, format!("What if I wrote {text}?")).await?;
        assert!(self.correct(&hypothetical, None).await.is_err());
        let turn = send(&mut chat, model, text.clone()).await?;
        let repeated = send(&mut chat, model, text).await?;
        let preview = self.correct(&turn, None).await?;
        assert_eq!(preview["replacement_preview"], format!("{NEW}\n"));
        assert_eq!(
            preview["source"]["user_message"],
            json!(turn.source.user_message)
        );
        assert!(preview["source"]["witness"].is_string());
        let stale = self.correct(&repeated, None).await?;
        assert!(token(&stale)? != token(&preview)?);
        assert!(
            self.correct(&repeated, Some(token(&preview)?))
                .await
                .is_err()
        );
        let pending = self.inspect().await?;
        assert_eq!(pending["revision"], 1);
        assert!(pending.get("correction_sequence").is_none());
        recall(&mut chat, model, OLD, NEW).await?;

        let applied = self.correct(&turn, Some(token(&preview)?)).await?;
        assert_eq!(applied["state"], "applied");
        assert_eq!(applied["revision"], 2);
        assert_eq!(applied["source"], preview["source"]);
        assert_eq!(applied["canonical_session"], grant["canonical_session"]);
        assert_eq!(applied["expires_at"], grant["expires_at"]);
        assert_eq!(applied["previous_fact_digest"], grant["fact_digest"]);
        assert_ne!(applied["fact_digest"], grant["fact_digest"]);
        assert!(self.correct(&repeated, Some(token(&stale)?)).await.is_err());
        let status = self.inspect().await?;
        assert_eq!(status["revision"], 2);
        assert_eq!(status["correction_sequence"], applied["source"]["sequence"]);
        Ok(Reviewed {
            turn,
            repeated,
            preview,
            applied,
            status,
        })
    }

    async fn verify(
        &self,
        reviewed: Reviewed,
        chat: &mut sdk::AssistantConversation<'_>,
        model: &mut LoopbackModel,
    ) -> TestResult {
        let Reviewed {
            turn,
            repeated,
            preview,
            applied,
            status,
        } = reviewed;
        let before = chat.page(None, NonZeroU16::MIN).await?;
        assert!(before.can_submit && before.history.messages.len() == 1);
        assert_eq!(self.inspect().await?, status);
        let replay = self.correct(&turn, Some(token(&preview)?)).await?;
        assert_eq!(replay["state"], "already_observed");
        assert_eq!(replay["revision"], applied["revision"]);
        assert_eq!(replay["source"], applied["source"]);
        assert_eq!(replay["fact_digest"], applied["fact_digest"]);
        assert_eq!(self.inspect().await?, status);
        let after = chat.page(None, NonZeroU16::MIN).await?;
        assert!(before.history.messages == after.history.messages);
        recall(chat, model, NEW, OLD).await?;

        // A later identical message advances the cursor after its own review
        // without publishing another revision of the same fact.
        let equal = self.correct(&repeated, None).await?;
        let observed = self.correct(&repeated, Some(token(&equal)?)).await?;
        assert_eq!(observed["state"], "observed");
        assert_eq!(observed["revision"], 2);
        assert_eq!(observed["fact_digest"], applied["fact_digest"]);
        assert_eq!(
            observed["source"]["user_message"],
            json!(repeated.source.user_message)
        );
        let cursor = |row: &Value| row["correction_sequence"].as_u64().ok_or("missing cursor");
        let advanced = self.inspect().await?;
        assert_eq!(
            advanced["correction_sequence"],
            observed["source"]["sequence"]
        );
        assert!(cursor(&advanced)? > cursor(&status)?);
        assert!(self.correct(&turn, None).await.is_err());

        let fresh = self.grant().await?;
        assert_eq!(fresh["revision"], 3);
        assert!(self.correct(&repeated, None).await.is_err());
        assert!(self.inspect().await?.get("correction_sequence").is_none());
        recall(chat, model, OLD, NEW).await
    }
}
