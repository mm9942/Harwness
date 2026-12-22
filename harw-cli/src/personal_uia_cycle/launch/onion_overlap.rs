//! Live fixture only: one real Host, one published Client Onion and the
//! original sender, a read-only observer and an enrolled device without a
//! personal grant. Each overlap reopens the same host state and job.

use std::{num::NonZeroU16, sync::Mutex};

use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};
use harw_node_listener::StreamIntake;
use harw_node_transport::{
    LocalNode, ML_DSA_65_SIGNATURE_LEN, NodeIdentity, NodeSigner, NodeVerifier, PinnedPeers,
    SignFuture, SignerError, TranscriptWrappedSigner, TranscriptWrappedVerifier,
};
use harw_onion::{OnionClient, OnionClientConfig, OnionServer, OnionServerConfig};
use harw_protocol::{
    PortError,
    uia::{
        AssistantHistoryMessage, AssistantHistoryRole, AssistantInstanceRef, AssistantJobState,
        AssistantJobStatusReply, AssistantJobStatusRequest, AssistantSubmitOutcome,
        AssistantSubmitStatus, AssistantWorkDriverStatusReply, DiscoveryRequest,
    },
};
use harw_registry_defaults::ConfigAgents;
use harw_session_host::uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord};
use harw_session_remote::{
    AssistantActivityConnection, AssistantConversationConnection, AssistantHistoryConnection,
    AssistantHistoryCursor, AssistantReceiptRecoveryScope, ConnectCancellation, ConnectionProfile,
    OnionConnectBudgets, OnionConnector,
};
use harw_session_store::{TranscriptReader, TranscriptStore};
use harw_types::{ItemId, NodeId, SessionId};

use super::*;
use crate::session_serve_remote::{RemoteIngress, RemoteServeConfig, start_remote_ingress};

#[path = "supervised_client_tests.rs"]
mod supervised;
#[path = "interrupted_admission_tests.rs"]
mod interrupted_admission;

const TOR_BOOTSTRAP: Duration = Duration::from_secs(240);
const TOR_STEP: Duration = Duration::from_secs(60);
pub(super) const BARRIER: Duration = Duration::from_secs(100);
const FOREGROUND: Duration = Duration::from_secs(40);
const RESTART: Duration = Duration::from_secs(20);
pub(super) const MESSAGE: &str = "Overlap test: please reply with the usual sun canary.";
pub(super) const REPLY: &str = "The usual sun canary is here.";

pub(super) const ORIGIN_REPLY: &str = "I can review that file.";
pub(super) const RESULT_QUESTION: &str = "/recall cycle-result What still needs my decision?";
pub(super) const RESULT_REPLY: &str = "The check passed. Your acceptance is pending.";
pub(super) const GOAL_QUESTION: &str = "/recall goal-result What does the receipt establish?";
pub(super) const GOAL_REPLY: &str =
    "The job completed. Verification and acceptance require separate evidence.";

pub(super) fn latest_user_contains(request: &Value, text: &str) -> bool {
    request["messages"]
        .as_array()
        .and_then(|messages| messages.iter().rfind(|message| message["role"] == "user"))
        .is_some_and(|message| message["content"].to_string().contains(text))
}

// OpenAI Chat appends the guarded recall block as a separate user message
// after the conversation. Neither an older question nor text in that block
// identifies the current turn.
fn check_result_turn(request: &Value, expected: &str, report: &str) -> Result<(), &'static str> {
    let Some([.., question, recall]) = request["messages"].as_array().map(Vec::as_slice) else {
        return Err("missing question and recall pair");
    };
    if question["role"] != "user" || question["content"] != expected {
        return Err("wrong current result question");
    }
    let data = recall["content"].as_str().ok_or("missing recall text")?;
    if recall["role"] != "user"
        || !data.starts_with("=== BEGIN DATA BLOCK ===\n")
        || !data.ends_with("=== END DATA BLOCK ===\n")
    {
        return Err("missing separate recall data block");
    }
    let guarded = format!(
        "\n| {}\n",
        report.trim_end_matches('\n').replace('\n', "\n| ")
    );
    if report.is_empty() || !data.contains(&guarded) {
        return Err("recall block lacks the confirmed receipt");
    }
    Ok(())
}

#[test]
fn result_turn_requires_the_current_question_and_its_separate_reviewed_data() {
    let report = "Fixture receipt.\nAcceptance pending.\n";
    let block = concat!(
        "=== BEGIN DATA BLOCK ===\n",
        "| Fixture receipt.\n| Acceptance pending.\n",
        "=== END DATA BLOCK ===\n",
    );
    let user = |text: &str| json!({"role": "user", "content": text});
    let request = json!({"messages": [
        user(MESSAGE), {"role": "assistant", "content": REPLY},
        user(RESULT_QUESTION), user(block),
    ]});
    let preview = ForegroundBarrier::default();
    assert!(preview.receive_result(request.clone()).is_err());
    let confirmed = ForegroundBarrier::default();
    assert!(
        confirmed
            .approved_report
            .set((RESULT_QUESTION, report.to_owned()))
            .is_ok()
    );
    assert!(confirmed.receive_result(request.clone()).is_ok());
    assert!(confirmed.receive_result(request.clone()).is_err());
    assert!(check_result_turn(&request, RESULT_QUESTION, "Different receipt.\n").is_err());
    assert!(check_result_turn(&request, GOAL_QUESTION, report).is_err());
    let goal = json!({"messages": [
        user(MESSAGE), {"role": "assistant", "content": REPLY},
        user(GOAL_QUESTION), user(block),
    ]});
    assert!(check_result_turn(&goal, GOAL_QUESTION, report).is_ok());
    assert!(check_result_turn(&goal, RESULT_QUESTION, report).is_err());
    for messages in [
        json!([user(RESULT_QUESTION)]),
        json!([user(RESULT_QUESTION), user(MESSAGE), user(block)]),
        json!([user(RESULT_QUESTION), {"role": "system", "content": block}]),
        json!([user(RESULT_QUESTION), user(report)]),
    ] {
        assert!(
            check_result_turn(&json!({"messages": messages}), RESULT_QUESTION, report).is_err()
        );
    }
}

pub(super) fn install_definition(
    home: &Path,
    profile: &Path,
    profile_name: &str,
    state: &Path,
    record: &mut PersonalUiaRecord,
) -> TestResult {
    // The real host resolves the profile from its dedicated fixture home.
    fs::write(home.join("active_profile"), profile_name)?;
    if harw_home::active_profile_name(home) != profile_name {
        return Err("run the live fixture without an in-process profile override".into());
    }
    let source = profile.join("agents/fixture-uia");
    fs::create_dir_all(&source)?;
    fs::write(
        source.join("definition.toml"),
        format!(
            "schema = \"harwness.agent/v1\"\nid = {:?}\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"chat\"\nname = \"Overlap Fixture\"\n",
            record.definition.id,
        ),
    )?;
    let config = harw_config::discover_config(&[home.to_path_buf(), profile.to_path_buf()])?;
    let definitions = ConfigAgents::from_config(&config)?;
    let actual = definitions
        .executable_agents
        .get(&record.definition.id)
        .ok_or("missing overlap fixture definition")?;
    let previous = record.config_revision;
    record.definition.digest = actual.snapshot_id().to_string().parse()?;
    record.definition.revision = record
        .definition
        .revision
        .checked_add(1)
        .ok_or("definition revision overflow")?;
    record.config_revision = previous.checked_add(1).ok_or("config revision overflow")?;
    PersonalUiaCatalog::open(&state.join("catalog"))?.compare_and_set(Some(previous), record)?;
    Ok(())
}

#[derive(Default)]
pub(super) struct OriginBarrier {
    pub(super) arrived: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}

/// The model cannot return its answer until the submitting future stops being
/// polled. The independent history reader observes the durable pair.
#[derive(Default)]
pub(super) struct ForegroundBarrier {
    pub(super) origin: Option<OriginBarrier>,
    pub(super) arrived: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
    pub(super) calls: AtomicUsize,
    pub(super) provider_requests: AtomicUsize,
    pub(super) approved_report: OnceLock<(&'static str, String)>,
    pub(super) result_request: OnceLock<Result<Value, &'static str>>,
}

impl ForegroundBarrier {
    pub(super) fn receive_result(&self, request: Value) -> Result<(), &'static str> {
        let checked = self
            .approved_report
            .get()
            .ok_or("result request before owner confirmation")
            .and_then(|(question, report)| check_result_turn(&request, question, report));
        self.result_request
            .set(checked.map(|()| request))
            .map_err(|_| "duplicate result request")?;
        checked
    }

    pub(super) fn verified_request(
        &self,
        discussion: TestResult,
        before: usize,
        count: usize,
    ) -> TestResult<&Value> {
        if let Err(error) = discussion {
            let stage = match self.result_request.get() {
                None if count == before => "no result request reached the provider",
                None => "provider received HTTP but did not reach the result check",
                Some(Err(reason)) => *reason,
                Some(Ok(_)) => "provider accepted the question and receipt",
            };
            return Err(format!("{error} (provider requests {before} -> {count}, {stage})").into());
        }
        assert_eq!(count, before + 1);
        let request = self
            .result_request
            .get()
            .ok_or("missing result model request")?
            .as_ref()
            .map_err(|reason| *reason)?;
        Ok(request)
    }
}

pub(super) struct PendingForeground {
    checkpoint: Vec<u8>,
    running: AssistantJobStatusReply,
    before: AssistantHistoryCursor,
    user: ItemId,
    assistant: ItemId,
}

pub(super) struct LiveHost {
    pending: Option<PendingForeground>,
    connector: OnionConnector,
    profile: ConnectionProfile,
    server: OnionServer,
    ingress: Option<RemoteIngress>,
    intake: Arc<Mutex<Option<StreamIntake>>>,
    config: RemoteServeConfig,
    node: LocalNode,
    verifier: Arc<dyn NodeVerifier>,
}

pub(super) struct FixtureHost {
    pub(super) ingress: RemoteIngress,
    pub(super) node: LocalNode,
    pub(super) phone: LocalNode,
    config: RemoteServeConfig,
    verifier: Arc<dyn NodeVerifier>,
}

pub(super) struct ApprovalTranscript {
    store: TranscriptStore,
    session: SessionId,
    snapshot: TranscriptReader,
}

impl ApprovalTranscript {
    pub(super) fn confirm_unchanged(self) -> TestResult {
        assert!(
            self.store
                .confirm_snapshot_durable(&self.session, &self.snapshot)?
        );
        Ok(())
    }
}

impl FixtureHost {
    pub(super) async fn open(
        home: &Path,
        profile: &Path,
        remote: &Path,
        extra: Option<(&str, u8)>,
    ) -> TestResult<Self> {
        let node = fixture_node(COORDINATOR, 30)?;
        let phone = fixture_node(ORIGIN, 31)?;
        let mut pins = PinnedPeers::new();
        pins.pin_identity(&phone.identity)?;
        pins.pin_identity(&fixture_node(OTHER_DEVICE, 32)?.identity)?;
        if let Some((name, seed)) = extra {
            pins.pin_identity(&fixture_node(name, seed)?.identity)?;
        }
        let verifier: Arc<dyn NodeVerifier> = Arc::new(TranscriptWrappedVerifier::new(pins));
        let mut config = RemoteServeConfig::new(&profile.join(STATE_DIR_NAME), home, profile);
        let peer_file = tokio::fs::read(remote.join(crate::session_listener::PEERS_FILE)).await?;
        config.peer_pins_digest = Some(*blake3::hash(&peer_file).as_bytes());
        let ingress = open_host(&config, &node, &verifier).await?;
        Ok(Self {
            ingress,
            node,
            phone,
            config,
            verifier,
        })
    }
}

pub(super) fn dialer(
    root: &Path,
    node: &LocalNode,
    phone: LocalNode,
    locator: &harw_onion::OnionLocator,
) -> TestResult<(ConnectionProfile, OnionConnector)> {
    let profile = ConnectionProfile::from_json(
        &json!({
            "version": 1, "label": "Personal UIA overlap",
            "server_node_id": node.identity.node_id,
            "server_public_key_hex": node.identity.public_key.iter()
                .map(|byte| format!("{byte:02x}")).collect::<String>(),
            "onion": locator.to_string(),
        })
        .to_string(),
    )?;
    let mut server_pin = PinnedPeers::new();
    server_pin.pin_identity(&node.identity)?;
    let client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
        root.join("overlap-client-state"),
        root.join("overlap-client-cache"),
    ))?);
    let connector = OnionConnector::with_client(
        phone,
        Arc::new(TranscriptWrappedVerifier::new(server_pin)),
        client,
    )
    .with_budgets(OnionConnectBudgets {
        bootstrap: TOR_BOOTSTRAP,
        dial: TOR_STEP,
        node_handshake: TOR_STEP,
    });
    Ok((profile, connector))
}

impl LiveHost {
    pub(super) async fn start(
        root: &Path,
        home: &Path,
        profile: &Path,
        remote: &Path,
    ) -> TestResult<Self> {
        let FixtureHost {
            ingress,
            node,
            phone,
            config,
            verifier,
        } = FixtureHost::open(home, profile, remote, Some(UNGRANTED)).await?;
        let intake = Arc::new(Mutex::new(Some(ingress.intake())));
        let published = Arc::clone(&intake);
        let server = OnionServer::launch_verified(
            OnionServerConfig::new(
                root.join("overlap-server-state"),
                root.join("overlap-server-cache"),
            ),
            |_| {},
            move |stream| {
                let current = published.lock().ok().and_then(|intake| intake.clone());
                async move {
                    if let Some(intake) = current {
                        let _ = intake.serve_onion(stream, TOR_STEP).await;
                    }
                }
            },
        )
        .await?;
        if !server.wait_reachable(TOR_BOOTSTRAP).await {
            server.stop_and_join().await;
            return Err("overlap fixture Onion never became reachable".into());
        }
        let (profile, connector) = dialer(root, &node, phone, server.locator())?;
        Ok(Self {
            pending: None,
            connector,
            profile,
            server,
            ingress: Some(ingress),
            intake,
            config,
            node,
            verifier,
        })
    }

    pub(super) async fn export_origin(
        &self,
        instance: &AssistantInstanceRef,
        revision: NonZeroU64,
    ) -> TestResult<Vec<u8>> {
        let cancel = ConnectCancellation::new();
        let mut chat = self
            .connector
            .connect_assistant_conversation(&self.profile, &cancel)
            .await?;
        let page = chat
            .history(instance, revision, None, NonZeroU16::MIN, &cancel)
            .await?;
        assert!(page.can_submit && page.history.messages.is_empty());
        let intent = chat.prepare_submit(instance, revision, OBJECTIVE)?;
        let receipt = intent.receipt_handle();
        assert!(receipt.export_owner_work_reference().is_err());
        let AssistantSubmitOutcome::Completed {
            user_message,
            assistant_message,
        } = chat.submit_prepared(intent, &cancel).await?
        else {
            return Err("could not obtain a confirmed work origin".into());
        };
        let reference = receipt.export_owner_work_reference()?;
        assert_eq!(reference.user_message, user_message);
        assert_eq!(reference.assistant_message, assistant_message);
        Ok(reference.encode_document()?)
    }

    // Keep Arti, the real host and B on their normal runtime. A's authenticated
    // WebSocket runs only while this test drives its current-thread runtime.
    pub(super) fn recover_origin(
        &self,
        host: &tokio::runtime::Runtime,
        instance: &AssistantInstanceRef,
        revision: NonZeroU64,
        barrier: &OriginBarrier,
    ) -> TestResult<Vec<u8>> {
        use harw_node_transport::{ClientOptions, node_key_fingerprint};
        use harw_onion::rotation::LocatorGeneration;
        use harw_session_remote::{
            ChannelLiveness, PinnedOnionPublication, connect_assistant_conversation_over,
        };

        let cancel = ConnectCancellation::new();
        let selection = host.block_on(
            self.connector
                .connect_assistant_presentation(&self.profile, &cancel),
        )?;
        let selected = host.block_on(selection.presentation(instance, &cancel))?;
        assert!(selected.instance == *instance && selected.config_revision == revision);
        let scope = selection.receipt_recovery_scope()?;
        drop(selection);
        let history = host.block_on(
            self.observer()?
                .connect_assistant_history(&self.profile, &cancel),
        )?;
        let locator = self.profile.onion().ok_or("missing origin Onion")?;
        let client = self.connector.onion_client_owner();
        let stream = host.block_on(Box::pin(client.dial_assistant_retaining_client(
            locator,
            TOR_BOOTSTRAP,
            TOR_STEP,
        )))?;
        let target = PinnedOnionPublication {
            locator,
            locator_generation: LocatorGeneration::FIRST,
            node: self.profile.node_id(),
            key_fingerprint: node_key_fingerprint(self.profile.public_key())
                .ok_or("missing origin server pin")?,
        };
        let mut pins = PinnedPeers::new();
        pins.pin_identity(&self.node.identity)?;
        let sender = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let route = ConnectCancellation::new();
        let mut chat = sender.block_on(Box::pin(connect_assistant_conversation_over(
            stream,
            target,
            &fixture_node(ORIGIN, 31)?,
            &TranscriptWrappedVerifier::new(pins),
            &ClientOptions {
                handshake_timeout: TOR_STEP,
                ..ClientOptions::default()
            },
            &cancel,
            ChannelLiveness::new(route.clone(), None),
        )))?;
        let page =
            sender.block_on(chat.history(instance, revision, None, NonZeroU16::MIN, &cancel))?;
        assert!(page.can_submit && page.history.messages.is_empty());
        let intent = chat.prepare_submit(instance, revision, OBJECTIVE)?;
        let receipt = intent.receipt_handle();
        let checkpoint =
            receipt.encode_recovery_checkpoint(instance, revision, scope.binding_digest())?;
        assert!(receipt.export_owner_work_reference().is_err());

        let mut submit = Box::pin(chat.submit_prepared(intent, &cancel));
        let reached_model = sender.block_on(async {
            tokio::time::timeout(FOREGROUND, async {
                tokio::select! {
                    () = barrier.arrived.notified() => true,
                    _ = &mut submit => false,
                }
            })
            .await
        })?;
        if !reached_model {
            return Err("origin submit ended before the provider barrier".into());
        }
        // Both the submit future and A's socket reader are now stopped. Let
        // the provider finish and require B to see exactly one durable pair.
        barrier.release.notify_one();
        let limit = NonZeroU16::new(2).ok_or("origin history limit")?;
        let committed = host.block_on(async {
            tokio::time::timeout(FOREGROUND, async {
                loop {
                    let page = history
                        .history(instance, revision, None, limit, &cancel)
                        .await?;
                    if page.messages.len() == 2 {
                        return Ok::<_, PortError>(page);
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
        })??;
        let [user, assistant] = committed.messages.as_slice() else {
            return Err("missing committed origin pair".into());
        };
        assert!(committed.next.is_none() && !user.truncated && !assistant.truncated);
        assert_eq!(user.role, AssistantHistoryRole::User);
        assert_eq!(assistant.role, AssistantHistoryRole::Assistant);
        assert_eq!(user.text, OBJECTIVE);
        assert_eq!(assistant.text, ORIGIN_REPLY);

        drop(history);
        // Verify durable completion before retiring the route. Bound the
        // wait so A's four-minute submit timeout cannot explain the loss.
        let restored = scope.restore(instance, revision, &checkpoint)?;
        let status = host.block_on(async {
            tokio::time::timeout(BARRIER, async {
                let receipts = self
                    .connector
                    .connect_assistant_submit_status(&self.profile, &cancel)
                    .await?;
                let status = receipts
                    .lookup_receipt(instance, revision, &restored, &cancel)
                    .await?;
                Ok::<_, Box<dyn std::error::Error>>(status)
            })
            .await
        })??;
        let expected = AssistantSubmitStatus::Completed {
            user_message: user.id.clone(),
            assistant_message: assistant.id.clone(),
        };
        assert!(status == expected);
        // A saved checkpoint alone cannot become a work source.
        assert!(restored.export_owner_work_reference().is_err());
        assert!(receipt.export_owner_work_reference().is_err());

        // Retire the transport before A's reader can poll any response.
        // Leave the submit itself uncancelled and require its actual outcome.
        route.cancel();
        let outcome =
            sender.block_on(async { tokio::time::timeout(FOREGROUND, submit).await })??;
        assert!(matches!(outcome, AssistantSubmitOutcome::RefreshRequired));
        assert!(!cancel.is_cancelled() && !chat.can_submit());
        assert!(matches!(
            sender.block_on(chat.history(instance, revision, None, NonZeroU16::MIN, &cancel)),
            Err(PortError::Transport(reason)) if reason == "channel route retired"
        ));
        assert!(receipt.is_recoverable() && !receipt.has_owner_work_reference());
        assert!(receipt.export_owner_work_reference().is_err());
        drop(chat);
        drop(sender);

        // A new connection can now confirm the original live handle exactly.
        let receipts = host.block_on(
            self.connector
                .connect_assistant_submit_status(&self.profile, &cancel),
        )?;
        let status =
            host.block_on(receipts.lookup_receipt(instance, revision, &receipt, &cancel))?;
        assert!(status == expected);
        assert!(receipt.has_owner_work_reference());
        assert!(!restored.has_owner_work_reference());
        let reference = receipt.export_owner_work_reference()?;
        let original: Value = serde_json::from_slice(&checkpoint)?;
        assert_eq!(
            original["request"]["request_id"],
            reference.client_request_id.as_str()
        );
        assert!(reference.instance == *instance && reference.config_revision == revision);
        assert_eq!(reference.user_message, user.id);
        assert_eq!(reference.assistant_message, assistant.id);
        assert_eq!(
            reference.text_digest,
            ContentDigest::of(OBJECTIVE.as_bytes())
        );
        Ok(reference.encode_document()?)
    }

    fn observer(&self) -> TestResult<OnionConnector> {
        self.peer(OTHER_DEVICE, 32)
    }

    fn peer(&self, name: &str, seed: u8) -> TestResult<OnionConnector> {
        let mut pins = PinnedPeers::new();
        pins.pin_identity(&self.node.identity)?;
        Ok(OnionConnector::with_client(
            fixture_node(name, seed)?,
            Arc::new(TranscriptWrappedVerifier::new(pins)),
            self.connector.onion_client_owner(),
        )
        .with_budgets(OnionConnectBudgets {
            bootstrap: TOR_BOOTSTRAP,
            dial: TOR_STEP,
            node_handshake: TOR_STEP,
        }))
    }

    // Use the exact fresh selector that worked for B. A failed handshake,
    // a stale epoch or a transport error cannot satisfy this refusal.
    async fn denied_reader(
        &self,
        instance: &AssistantInstanceRef,
        revision: NonZeroU64,
        cancel: &ConnectCancellation,
    ) -> TestResult<OnionConnector> {
        let peer = self.peer(UNGRANTED.0, UNGRANTED.1)?;
        let mut chat = peer
            .connect_assistant_conversation(&self.profile, cancel)
            .await?;
        assert_eq!(chat.coordinator_epoch(), instance.coordinator.epoch.get());
        assert!(matches!(
            chat.history(instance, revision, None, NonZeroU16::MIN, cancel)
                .await,
            Err(PortError::NotFound)
        ));
        assert!(!chat.can_submit());
        Ok(peer)
    }

    // Keep both slots on A for the conversation and independent history.
    // Drop the reader after the first pair to free one slot for status.
    pub(super) async fn prepare_goal(&self) -> TestResult<GoalVisits> {
        let cancel = ConnectCancellation::new();
        let (chat, history) = tokio::try_join!(
            self.connector
                .connect_assistant_conversation(&self.profile, &cancel),
            self.connector
                .connect_assistant_history(&self.profile, &cancel),
        )?;
        Ok(GoalVisits {
            chat,
            history,
            cancel,
        })
    }

    pub(super) async fn chat_during_approval(
        &self,
        binary: &Path,
        home: &Path,
        selector: &AssistantWorkDriverStatusRequest,
    ) -> TestResult<ApprovalTranscript> {
        use super::approval_process::review_chat_access;

        let device = DeviceId::try_from_str(ORIGIN)?;
        let work = &selector.work_id;
        let id = selector.instance.key.instance_id.as_str();
        let owner = Target::open(home, &device, Some(id)).await?;
        let selected = instance(owner.record(), selector.instance.coordinator.epoch);
        let revision = owner.record().config_revision;
        assert!(selected == selector.instance);
        assert_eq!(revision, selector.config_revision);
        let session = owner.record().canonical_session.clone();
        let store = TranscriptStore::new(&owner.instance_dir().join("transcripts"));
        let before = harw_session_store::head(&store, &session)?;
        let mut visits = self.prepare_goal().await?;
        // The approved Goal belongs to this device. Its launch grants no chat.
        assert!(matches!(
            visits
                .chat
                .history(&selected, revision, None, NonZeroU16::MIN, &visits.cancel)
                .await,
            Err(PortError::NotFound)
        ));
        assert!(!visits.chat.can_submit());
        let grant = review_chat_access(
            binary,
            home,
            id,
            "grant-personal",
            &["--read-conversation", "--send-messages", "--until-revoked"],
        )
        .await?;
        assert_eq!(grant["until_revoked"], true);
        assert_eq!(grant.get("expires_at"), Some(&Value::Null));
        assert_eq!(
            grant["capabilities"],
            serde_json::json!(["discover", "read_conversation", "send_message"])
        );

        // complete_foreground checks both message IDs, roles and exact text
        // on a second authenticated connection under a single response deadline.
        let started = Instant::now();
        let mut chat = visits.complete_foreground(&selected, revision).await?;
        let elapsed = started.elapsed();
        let [user, reply] = chat.original.as_slice() else {
            return Err("missing approval-time chat pair".into());
        };
        assert_ne!(user.id, reply.id);
        assert_ne!(user.id.as_str(), work.as_str());
        assert_ne!(reply.id.as_str(), work.as_str());
        eprintln!(
            "blocked Goal {work}, foreground user {}, reply {}, read back in {elapsed:?}",
            user.id, reply.id
        );
        let cancel = ConnectCancellation::new();
        self.denied_reader(&selected, revision, &cancel).await?;
        // Even the original device and exact Owner export cannot turn the
        // independent chat grant into permission to observe the parked work.
        let activity = self
            .connector
            .connect_assistant_work_driver(&self.profile, &cancel)
            .await?;
        assert!(matches!(
            activity.work_driver_status(selector.clone(), &cancel).await,
            Err(PortError::NotFound)
        ));
        // The grant is independent of the parked job. Withdrawal must block
        // the next read on the very connection that completed the message.
        let removed = review_chat_access(binary, home, id, "revoke-personal", &[]).await?;
        assert_eq!(removed["expected_grant_revision"], grant["grant_revision"]);
        assert!(matches!(
            chat.chat
                .history(&selected, revision, None, NonZeroU16::MIN, &chat.cancel)
                .await,
            Err(PortError::NotFound)
        ));
        assert!(!chat.chat.can_submit());
        let after = harw_session_store::head(&store, &session)?;
        assert_eq!(after.next_sequence, before.next_sequence + 3);
        let snapshot = store.snapshot_reader(&session, after.len)?;
        Ok(ApprovalTranscript {
            store,
            session,
            snapshot,
        })
    }

    pub(super) async fn check_goal_completion(
        &self,
        selector: AssistantWorkDriverStatusRequest,
        revision: u64,
    ) -> TestResult<AssistantWorkDriverStatusReply> {
        let cancel = ConnectCancellation::new();
        let activity = self
            .connector
            .connect_assistant_work_driver(&self.profile, &cancel)
            .await?;
        let completed = activity
            .work_driver_status(selector.clone(), &cancel)
            .await?;
        assert!(completed.request == selector);
        assert_eq!(completed.state, AssistantJobState::Completed);
        assert_eq!(completed.attempt_epoch, 1);
        assert_eq!(completed.job_revision, revision);
        let mut changed = selector;
        changed.admission = ContentDigest::of(b"different prepared Goal");
        assert!(matches!(
            activity.work_driver_status(changed, &cancel).await,
            Err(PortError::NotFound)
        ));
        Ok(completed)
    }

    async fn reopen_goal(
        &mut self,
        completed: &AssistantWorkDriverStatusReply,
        messages: &[AssistantHistoryMessage],
    ) -> TestResult {
        self.restart_ingress().await?;
        let cancel = ConnectCancellation::new();
        let reader = self.observer()?;
        let selection = reader
            .connect_assistant_presentation(&self.profile, &cancel)
            .await?;
        let old = &completed.request;
        assert!(matches!(
            selection.presentation(&old.instance, &cancel).await,
            Err(PortError::Denied(_))
        ));
        let page = selection
            .discover(&DiscoveryRequest::default(), &cancel)
            .await?;
        let [row] = page.entries.as_slice() else {
            return Err("expected one personal UIA after Goal restart".into());
        };
        assert!(page.next.is_none());
        let epoch = row.instance.coordinator.epoch;
        assert!(epoch > old.instance.coordinator.epoch);
        // Only the epoch may change. The pin, owner, job, admission,
        // configuration and terminal attempt all remain the same.
        let mut expected = completed.clone();
        expected.request.instance.coordinator.epoch = epoch;
        let fresh = &expected.request.instance;
        let revision = old.config_revision;
        assert!(row.instance == *fresh && row.config_revision == revision);
        let selected = selection.presentation(fresh, &cancel).await?;
        assert!(selected.instance == *fresh && selected.config_revision == revision);
        drop(selection);

        let activity = reader
            .connect_assistant_work_driver(&self.profile, &cancel)
            .await?;
        let observed = activity
            .work_driver_status(expected.request.clone(), &cancel)
            .await?;
        assert!(observed.follows(completed) && observed == expected);
        drop(activity);
        let denied = self.denied_reader(fresh, revision, &cancel).await?;
        let private = denied
            .connect_assistant_work_driver(&self.profile, &cancel)
            .await?;
        assert!(matches!(
            private
                .work_driver_status(expected.request.clone(), &cancel)
                .await,
            Err(PortError::NotFound)
        ));
        drop(private);

        let (mut author, mut peer) = tokio::try_join!(
            self.connector
                .connect_assistant_conversation(&self.profile, &cancel),
            reader.connect_assistant_conversation(&self.profile, &cancel),
        )?;
        let limit = NonZeroU16::new(4).ok_or("Goal discussion history size")?;
        let (a, b) = tokio::try_join!(
            author.history(fresh, revision, None, limit, &cancel),
            peer.history(fresh, revision, None, limit, &cancel),
        )?;
        assert!(a.can_submit && !b.can_submit);
        assert!(a.history.next.is_none() && b.history.next.is_none());
        assert!(a.history.messages.as_slice() == messages);
        assert!(b.history.messages.as_slice() == messages);
        assert!(peer.prepare_submit(fresh, revision, GOAL_QUESTION).is_err());
        Ok(())
    }

    pub(super) async fn prepare_cycle(
        &self,
        instance: &AssistantInstanceRef,
        revision: NonZeroU64,
    ) -> TestResult<LiveVisits> {
        let cancel = ConnectCancellation::new();
        let presentation = self
            .connector
            .connect_assistant_presentation(&self.profile, &cancel)
            .await?;
        let selected = presentation.presentation(instance, &cancel).await?;
        assert!(selected.instance == *instance && selected.config_revision == revision);
        let scope = presentation.receipt_recovery_scope()?;
        drop(presentation);
        let reader = self.observer()?;
        let (mut chat, activity, history) = tokio::try_join!(
            self.connector
                .connect_assistant_conversation(&self.profile, &cancel),
            reader.connect_assistant_activity(&self.profile, &cancel),
            reader.connect_assistant_history(&self.profile, &cancel),
        )?;
        let page = chat
            .history(instance, revision, None, NonZeroU16::MIN, &cancel)
            .await?;
        assert!(page.can_submit);
        Ok(LiveVisits {
            scope,
            history,
            chat,
            activity,
            cancel,
        })
    }

    pub(super) async fn restart(&mut self, pending: PendingForeground) -> TestResult {
        self.pending = Some(pending);
        self.restart_ingress().await
    }

    async fn restart_ingress(&mut self) -> TestResult {
        tokio::time::timeout(RESTART, async {
            self.intake
                .lock()
                .map_err(|_| "overlap intake lock")?
                .take();
            self.ingress
                .take()
                .ok_or("missing initial Host")?
                .shutdown()
                .await;
            let fresh = open_host(&self.config, &self.node, &self.verifier).await?;
            *self.intake.lock().map_err(|_| "overlap intake lock")? = Some(fresh.intake());
            self.ingress = Some(fresh);
            Ok(())
        })
        .await?
    }

    // The completed job, its observation grant and a successful owner
    // preview still confer no right to send the result to the model.
    pub(super) async fn probe_preview(
        &self,
        fresh: &AssistantInstanceRef,
        revision: NonZeroU64,
    ) -> TestResult<AssistantSubmitReceiptHandle> {
        let cancel = ConnectCancellation::new();
        let mut chat = self
            .connector
            .connect_assistant_conversation(&self.profile, &cancel)
            .await?;
        reject_preview(
            &mut chat,
            &cancel,
            fresh,
            revision,
            4,
            "/recall cycle-result Is the preview available?",
        )
        .await
    }

    pub(super) async fn complete(
        mut self,
        fresh: &AssistantInstanceRef,
        revision: NonZeroU64,
        work: &WorkId,
        expected_revision: u64,
        attempt: u64,
        ungranted: &AssistantSubmitReceiptHandle,
    ) -> TestResult {
        let verify = async {
            let cancel = ConnectCancellation::new();
            let pending = self.pending.take().ok_or("lost pre-dispatch checkpoint")?;
            let selection = self
                .connector
                .connect_assistant_presentation(&self.profile, &cancel)
                .await?;
            let selected = selection.presentation(fresh, &cancel).await?;
            assert!(selected.instance == *fresh && selected.config_revision == revision);
            let scope = selection.receipt_recovery_scope()?;
            assert!(scope.restore(fresh, revision, &pending.checkpoint).is_err());
            let historical =
                scope.restore_after_reselection(fresh, revision, &pending.checkpoint)?;
            drop(selection);
            // Recover only after fresh selection, then finish the status
            // lookup before opening the activity visit on this same device.
            let receipts = self
                .connector
                .connect_assistant_submit_status(&self.profile, &cancel)
                .await?;
            let recovered = receipts
                .lookup_receipt(fresh, revision, &historical, &cancel)
                .await?;
            assert!(matches!(recovered,
                AssistantSubmitStatus::Completed { user_message, assistant_message }
                    if user_message == pending.user && assistant_message == pending.assistant
            ));
            assert!(!historical.has_owner_work_reference());
            assert!(historical.export_owner_work_reference().is_err());
            // The later grant cannot retroactively commit the preview probe.
            // Retire that request. The reviewed question is a distinct turn.
            assert!(matches!(
                receipts
                    .lookup_receipt(fresh, revision, ungranted, &cancel)
                    .await?,
                AssistantSubmitStatus::Unknown
            ));
            ungranted.purge();
            // The same request ID on A cannot authenticate changed text.
            let mut changed: Value = serde_json::from_slice(&pending.checkpoint)?;
            changed["text_digest"] = serde_json::to_value(ContentDigest::of(b"changed text"))?;
            let wrong =
                scope.restore_after_reselection(fresh, revision, &serde_json::to_vec(&changed)?)?;
            assert!(matches!(
                receipts
                    .lookup_receipt(fresh, revision, &wrong, &cancel)
                    .await,
                Err(PortError::NotFound)
            ));
            assert!(!wrong.is_recoverable());
            drop(receipts);
            let activity = self
                .connector
                .connect_assistant_activity(&self.profile, &cancel)
                .await?;
            let status = activity
                .job_status(job_request(fresh, revision, work), &cancel)
                .await?;
            assert_eq!(status.work_id, *work);
            assert_eq!(status.state, AssistantJobState::Completed);
            assert_eq!(status.job_revision, expected_revision);
            let result = status.result.ok_or("fixture omitted verified result")?;
            assert_eq!(result.attempt_epoch.get(), attempt);
            assert_eq!(result.verified_criteria.get(), 1);
            assert!(result.requires_owner_acceptance);
            drop(activity);
            Box::pin(self.discuss_result(fresh, revision, &status, &pending)).await
        }
        .await;
        self.shutdown().await;
        verify
    }

    async fn discuss_result(
        &self,
        fresh: &AssistantInstanceRef,
        revision: NonZeroU64,
        completed: &AssistantJobStatusReply,
        pending: &PendingForeground,
    ) -> TestResult {
        let cancel = ConnectCancellation::new();
        let reader = self.observer()?;
        let selection = reader
            .connect_assistant_presentation(&self.profile, &cancel)
            .await?;
        let selected = selection.presentation(fresh, &cancel).await?;
        assert!(selected.instance == *fresh && selected.config_revision == revision);
        // ReadConversation allows B to see the pair, but its route/device
        // binding cannot restore the pending request saved by A.
        let scope = selection.receipt_recovery_scope()?;
        assert!(matches!(
            scope.restore_after_reselection(fresh, revision, &pending.checkpoint),
            Err(PortError::Denied(_))
        ));
        // Also reach the host with B's own binding and the same synthetic
        // request ID and digest. A's receipt stays private despite shared history.
        let mut checkpoint: Value = serde_json::from_slice(&pending.checkpoint)?;
        checkpoint["source"] = serde_json::to_value(scope.binding_digest())?;
        let foreign =
            scope.restore_after_reselection(fresh, revision, &serde_json::to_vec(&checkpoint)?)?;
        drop(selection);
        let activity = reader
            .connect_assistant_activity(&self.profile, &cancel)
            .await?;
        let current = activity
            .job_status(job_request(fresh, revision, &completed.work_id), &cancel)
            .await?;
        assert!(current.follows(&pending.running));
        assert!(current == *completed);
        drop(activity);
        let denied = self.denied_reader(fresh, revision, &cancel).await?;
        let (receipts, private) = tokio::try_join!(
            reader.connect_assistant_submit_status(&self.profile, &cancel),
            denied.connect_assistant_activity(&self.profile, &cancel),
        )?;
        assert!(matches!(
            receipts
                .lookup_receipt(fresh, revision, &foreign, &cancel)
                .await?,
            AssistantSubmitStatus::Unknown
        ));
        assert!(!foreign.has_owner_work_reference());
        foreign.purge();
        assert!(matches!(
            private
                .job_status(job_request(fresh, revision, &completed.work_id), &cancel)
                .await,
            Err(PortError::NotFound)
        ));
        drop((receipts, private));
        let (mut author, mut peer) = tokio::try_join!(
            self.connector
                .connect_assistant_conversation(&self.profile, &cancel),
            reader.connect_assistant_conversation(&self.profile, &cancel),
        )?;
        // History cursors are bound to a single visit. B must read a new
        // horizon after reconnecting to the successor coordinator.
        assert!(matches!(
            peer.history(
                fresh,
                revision,
                Some(&pending.before),
                NonZeroU16::MIN,
                &cancel
            )
            .await,
            Err(PortError::Denied(_))
        ));
        let page = author
            .history(fresh, revision, None, NonZeroU16::MIN, &cancel)
            .await?;
        assert!(page.can_submit);
        let intent = author.prepare_submit(fresh, revision, RESULT_QUESTION)?;
        let receipt = intent.receipt_handle();
        let AssistantSubmitOutcome::Completed {
            user_message,
            assistant_message,
        } = author.submit_prepared(intent, &cancel).await?
        else {
            return Err(format!(
                "approved result discussion returned RefreshRequired (recoverable={})",
                receipt.is_recoverable()
            )
            .into());
        };
        let limit = NonZeroU16::new(6).ok_or("history page size")?;
        let pair = NonZeroU16::new(2).ok_or("history pair size")?;
        let (a, b) = tokio::try_join!(
            author.history(fresh, revision, None, limit, &cancel),
            peer.history(fresh, revision, None, pair, &cancel),
        )?;
        assert!(a.can_submit && !b.can_submit);
        assert!(
            peer.prepare_submit(fresh, revision, RESULT_QUESTION)
                .is_err()
        );
        let before = b.history.next.as_ref().ok_or("missing fresh B cursor")?;
        let earlier = peer
            .history(fresh, revision, Some(before), limit, &cancel)
            .await?;
        assert!(!earlier.can_submit && earlier.history.next.is_none() && a.history.next.is_none());
        let mut messages = earlier.history.messages;
        messages.extend(b.history.messages);
        assert!(a.history.messages == messages);
        let [source, welcome, overlap, recovered, question, answer] = messages.as_slice()
        else {
            return Err("missing one of three canonical turns".into());
        };
        assert_eq!(source.text, OBJECTIVE);
        assert_eq!(welcome.text, ORIGIN_REPLY);
        assert_eq!(overlap.id, pending.user);
        assert_eq!(overlap.text, MESSAGE);
        assert_eq!(recovered.id, pending.assistant);
        assert_eq!(recovered.text, REPLY);
        assert_eq!(question.id, user_message);
        assert_eq!(question.text, RESULT_QUESTION);
        assert_eq!(answer.id, assistant_message);
        assert_eq!(answer.text, RESULT_REPLY);
        assert_eq!(answer.role, AssistantHistoryRole::Assistant);
        Ok(())
    }

    pub(super) async fn shutdown(mut self) {
        self.server.stop_and_join().await;
        if let Some(ingress) = self.ingress.take() {
            ingress.shutdown().await;
        }
    }
}

async fn open_host(
    config: &RemoteServeConfig,
    node: &LocalNode,
    verifier: &Arc<dyn NodeVerifier>,
) -> TestResult<RemoteIngress> {
    Ok(start_remote_ingress(
        config,
        // The ordinary gateway fallback is irrelevant. The persistent
        // composer mounts the approved catalog route to the loopback model.
        Arc::new(harw_core::EchoModelProvider::new("unused fixture fallback")),
        node.clone(),
        Arc::clone(verifier),
        None,
    )
    .await?)
}

pub(super) struct LiveVisits {
    scope: AssistantReceiptRecoveryScope,
    history: AssistantHistoryConnection,
    chat: AssistantConversationConnection,
    activity: AssistantActivityConnection,
    cancel: ConnectCancellation,
}

pub(super) struct GoalVisits {
    history: AssistantHistoryConnection,
    chat: AssistantConversationConnection,
    cancel: ConnectCancellation,
}

// Keep the original conversation connection and its committed pair while
// the second slot is used for WorkDriver status and receipt lookup.
pub(super) struct GoalChat {
    chat: AssistantConversationConnection,
    cancel: ConnectCancellation,
    original: Vec<AssistantHistoryMessage>,
}

async fn reject_preview(
    chat: &mut AssistantConversationConnection,
    cancel: &ConnectCancellation,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    expected_messages: usize,
    text: &str,
) -> TestResult<AssistantSubmitReceiptHandle> {
    let limit = NonZeroU16::new(6).ok_or("preview history size")?;
    let before = chat
        .history(instance, revision, None, limit, cancel)
        .await?;
    assert!(before.can_submit && before.history.messages.len() == expected_messages);
    let probe = chat.prepare_submit(instance, revision, text)?;
    let receipt = probe.receipt_handle();
    assert!(matches!(
        chat.submit_prepared(probe, cancel).await?,
        AssistantSubmitOutcome::RefreshRequired
    ));
    assert!(!chat.can_submit() && receipt.is_recoverable());
    // A dropped transport can also yield RefreshRequired, but retires
    // this visit. A correlated refusal must leave its history readable.
    let after = chat
        .history(instance, revision, None, limit, cancel)
        .await?;
    assert!(after.can_submit && after.history.messages == before.history.messages);
    assert!(receipt.export_owner_work_reference().is_err());
    Ok(receipt)
}

impl GoalVisits {
    pub(super) async fn complete_foreground(
        mut self,
        instance: &AssistantInstanceRef,
        revision: NonZeroU64,
    ) -> TestResult<GoalChat> {
        tokio::time::timeout(FOREGROUND, async move {
            let page = self
                .chat
                .history(instance, revision, None, NonZeroU16::MIN, &self.cancel)
                .await?;
            assert!(page.can_submit);
            let AssistantSubmitOutcome::Completed {
                user_message,
                assistant_message,
            } = self
                .chat
                .submit(instance, revision, MESSAGE, &self.cancel)
                .await?
            else {
                return Err("Personal UIA foreground turn did not complete".into());
            };
            let limit = NonZeroU16::new(2).ok_or("page size")?;
            let page = self
                .history
                .history(instance, revision, None, limit, &self.cancel)
                .await?;
            let [user, assistant] = page.messages.as_slice() else {
                return Err("Personal UIA history is missing the committed pair".into());
            };
            assert_eq!(user.id, user_message);
            assert_eq!(user.role, AssistantHistoryRole::User);
            assert_eq!(user.text, MESSAGE);
            assert_eq!(assistant.id, assistant_message);
            assert_eq!(assistant.role, AssistantHistoryRole::Assistant);
            assert_eq!(assistant.text, REPLY);
            assert!(!user.truncated && !assistant.truncated);
            assert!(page.next.is_none());
            Ok(GoalChat {
                chat: self.chat,
                cancel: self.cancel,
                original: page.messages,
            })
        })
        .await?
    }
}

impl GoalChat {
    pub(super) async fn probe_preview(
        &mut self,
        selector: &AssistantWorkDriverStatusRequest,
    ) -> TestResult<AssistantSubmitReceiptHandle> {
        reject_preview(
            &mut self.chat,
            &self.cancel,
            &selector.instance,
            selector.config_revision,
            self.original.len(),
            "/recall goal-result Is the preview available?",
        )
        .await
    }

    pub(super) async fn discuss(
        mut self,
        host: &mut LiveHost,
        completed: &AssistantWorkDriverStatusReply,
        ungranted: &AssistantSubmitReceiptHandle,
    ) -> TestResult {
        let selector = &completed.request;
        let instance = &selector.instance;
        let revision = selector.config_revision;
        let receipts = host
            .connector
            .connect_assistant_submit_status(&host.profile, &self.cancel)
            .await?;
        assert!(matches!(
            receipts
                .lookup_receipt(instance, revision, ungranted, &self.cancel)
                .await?,
            AssistantSubmitStatus::Unknown
        ));
        ungranted.purge();
        drop(receipts);

        let limit = NonZeroU16::new(4).ok_or("Goal discussion history size")?;
        let before = self
            .chat
            .history(instance, revision, None, limit, &self.cancel)
            .await?;
        assert!(before.can_submit && before.history.messages == self.original);
        let AssistantSubmitOutcome::Completed {
            user_message,
            assistant_message,
        } = self
            .chat
            .submit(instance, revision, GOAL_QUESTION, &self.cancel)
            .await?
        else {
            return Err("approved Goal discussion returned RefreshRequired".into());
        };
        let after = self
            .chat
            .history(instance, revision, None, limit, &self.cancel)
            .await?;
        assert!(after.can_submit && after.history.next.is_none());
        let [question, answer] = after
            .history
            .messages
            .strip_prefix(self.original.as_slice())
            .ok_or("original Goal conversation changed")?
        else {
            return Err("expected exactly one new Goal discussion turn".into());
        };
        assert_eq!(question.id, user_message);
        assert_eq!(question.role, AssistantHistoryRole::User);
        assert_eq!(question.text, GOAL_QUESTION);
        assert_eq!(answer.id, assistant_message);
        assert_eq!(answer.role, AssistantHistoryRole::Assistant);
        assert_eq!(answer.text, GOAL_REPLY);
        assert!(!question.truncated && !answer.truncated);
        drop(self);
        Box::pin(host.reopen_goal(completed, &after.history.messages)).await
    }
}

impl LiveVisits {
    pub(super) async fn exercise(
        mut self,
        selector: AssistantJobStatusRequest,
        barrier: &ForegroundBarrier,
    ) -> TestResult<PendingForeground> {
        tokio::time::timeout(FOREGROUND, async {
            // B receives the exact selector returned to the admitting CLI.
            let status = self
                .activity
                .job_status(selector.clone(), &self.cancel)
                .await?;
            let instance = &selector.instance;
            let revision = selector.config_revision;
            // Reissue the exact proof over the already-open carrier. Time
            // spent starting the external CLI cannot age out the proof used.
            let page = self
                .chat
                .history(instance, revision, None, NonZeroU16::MIN, &self.cancel)
                .await?;
            assert!(page.can_submit);
            assert_eq!(status.work_id, selector.work_id);
            assert_eq!(status.state, AssistantJobState::Running);
            assert!(status.result.is_none());

            let intent = self.chat.prepare_submit(instance, revision, MESSAGE)?;
            let checkpoint = intent.receipt_handle().encode_recovery_checkpoint(
                instance, revision, self.scope.binding_digest(),
            )?;
            let submit = self.chat.submit_prepared(intent, &self.cancel);
            tokio::pin!(submit);
            tokio::select! {
                () = barrier.arrived.notified() => {}
                _ = &mut submit => return Err("foreground exited before reaching its provider".into()),
            }
            // Stop polling A before the provider replies. B must see the
            // committed pair while the worker is still parked. The submit
            // future is then dropped without consuming its acknowledgment.
            barrier.release.notify_one();
            let limit = NonZeroU16::new(2).ok_or("page size")?;
            loop {
                let page = self.history.history(instance, revision, None, limit, &self.cancel).await?;
                if let [user, assistant] = page.messages.as_slice()
                    && user.role == AssistantHistoryRole::User && user.text == MESSAGE
                    && assistant.role == AssistantHistoryRole::Assistant && assistant.text == REPLY
                {
                    assert!(!user.truncated && !assistant.truncated);
                    return Ok(PendingForeground {
                        checkpoint,
                        running: status,
                        before: page.next.ok_or("B did not see the older origin turn")?,
                        user: user.id.clone(),
                        assistant: assistant.id.clone(),
                    });
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await?
    }
}

pub(super) fn job_request(
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    work: &WorkId,
) -> AssistantJobStatusRequest {
    AssistantJobStatusRequest {
        instance: instance.clone(),
        config_revision: revision,
        trigger_id: WorkId::from_str(TRIGGER),
        work_id: work.clone(),
    }
}

struct SeedSigner(PqdsaKeyPair);

impl NodeSigner for SeedSigner {
    fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a> {
        let mut signature = vec![0u8; ML_DSA_65_SIGNATURE_LEN];
        let result = self
            .0
            .sign(transcript, &mut signature)
            .map(|len| {
                signature.truncate(len);
                signature
            })
            .map_err(|_| SignerError::new("fixture signing failed"));
        Box::pin(std::future::ready(result))
    }
}

fn fixture_node(name: &str, seed: u8) -> TestResult<LocalNode> {
    let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32])
        .map_err(|_| "fixture node seed invalid")?;
    let identity = NodeIdentity {
        node_id: NodeId::try_from_str(name)?,
        public_key: key.public_key().as_ref().to_vec(),
        key_ref: format!("fixture/{name}"),
    };
    Ok(LocalNode::new(
        identity,
        Arc::new(TranscriptWrappedSigner::new(SeedSigner(key))),
    ))
}
