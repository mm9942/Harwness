//! Exercise the real composer and exact HTTP dispatch gate without a live gateway.

use std::{
    num::NonZeroU64,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use harw_core::{
    ConversationHistory, CoreError, ModelError,
    cancel::CancelToken,
    state_store::StateStoreResult,
    turn_loop::{PersonalTurnPurpose, TurnOutcome},
};
use harw_extension_api::ExtFuture;
use harw_memory::{Fact, FactScope, FactStore, FactType};
use harw_protocol::{
    Cursor,
    items::TurnItem,
    uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantScope,
        CoordinatorRef, DefinitionRef,
    },
};
use harw_provider_http::ExactRequestAdmission;
use harw_types::{ContentDigest, ItemId, ModelId, NodeId, ProviderId, SessionId, TenantId};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::{build_fixture_with_default_provider_effort, fixture_builder};
use crate::{
    EntryKind, ModelSource, PersonalTurnAuthority, PersonalTurnCheck, PersonalTurnDisclosure,
    PersonalTurnFuture, PersonalTurnLease, PersonalTurnMessage, PersonalUiaBinding,
    load_config_with_agents,
    personal_data::PersonalDataSection,
    personal_recall::{
        CurrentFactAccess, PersonalFactNamespace, PersonalRecallAuthority, PersonalRecallCheck,
        PersonalRecallCommitGate, PersonalRecallInput, PersonalRecallSendCheck,
        ProcessorDestination, RemoteProcessingAuthority, fact_text_projection_digest,
    },
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const FACT: &str = "selected";
const DESCRIPTION: &str = "Fixture marker";
const PERMITTED: &str = "fixture-permitted-value";
const SIBLING: &str = "fixture-sibling-value";
const FOREIGN: &str = "fixture-foreign-value";

fn assert_no_foreign_text(text: &str) {
    assert!(!text.contains(SIBLING));
    assert!(!text.contains(FOREIGN));
}

#[cfg(target_os = "linux")]
fn watch_facts(stores: &[&FactStore]) -> Result<std::os::fd::OwnedFd> {
    use rustix::fs::inotify;

    let watch = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)?;
    for store in stores {
        inotify::add_watch(&watch, store.path_for(FACT)?, inotify::WatchFlags::ACCESS)?;
    }
    Ok(watch)
}

#[cfg(target_os = "linux")]
fn observed_read(watch: &std::os::fd::OwnedFd) -> Result<bool> {
    let mut buffer = [std::mem::MaybeUninit::uninit(); 512];
    let mut reader = rustix::fs::inotify::Reader::new(watch, &mut buffer);
    match reader.next() {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::AGAIN) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Withdrawal {
    BeforeDispatch,
    DeleteFactBeforeDispatch,
    RevokeSenderBeforeDispatch,
    AfterDispatch,
    Never,
}

struct Approval {
    checks: AtomicUsize,
    selected: PersonalFactNamespace,
    wrong_selector: AtomicBool,
    expiry: Mutex<jiff::Timestamp>,
    live: Arc<AtomicBool>,
    route: String,
    digest: ContentDigest,
}

impl PersonalRecallAuthority for Approval {
    fn current_access<'a>(&self, check: &PersonalRecallCheck<'a>) -> Option<CurrentFactAccess<'a>> {
        self.checks.fetch_add(1, Ordering::Relaxed);
        if check.source.owner != self.selected.owner
            || check.source.space != self.selected.space
            || check.source.storage_node != check.turn.binding.instance.coordinator.node.as_str()
            || check.name != FACT
        {
            self.wrong_selector.store(true, Ordering::Release);
        }
        let ProcessorDestination::RemoteInference(processor) = check.route.destination else {
            return None;
        };
        if !self.live.load(Ordering::Acquire)
            || check.name != FACT
            || processor.route != self.route.as_str()
        {
            return None;
        }
        Some(CurrentFactAccess {
            processor: Some(RemoteProcessingAuthority::from_verified_route(
                check.source,
                check.source.storage_node,
                processor,
            )),
        })
    }

    fn provider_pre_send(
        &self,
        check: &PersonalRecallCheck<'_>,
        digest: ContentDigest,
    ) -> Option<PersonalRecallSendCheck> {
        self.current_access(check)?;
        if digest != self.digest {
            return None;
        }
        let live = Arc::clone(&self.live);
        Some(Arc::new(move || live.load(Ordering::Acquire)))
    }

    fn commit_gate(
        &self,
        check: &PersonalRecallCheck<'_>,
        digest: ContentDigest,
    ) -> Option<(PersonalRecallCommitGate, jiff::Timestamp)> {
        let current = self.provider_pre_send(check, digest)?;
        let gate: PersonalRecallCommitGate = Arc::new(move |append| {
            if !current() {
                return Err(
                    harw_session_store::SessionStoreError::Io(std::io::Error::other(
                        "fixture disclosure withdrawn",
                    ))
                    .into(),
                );
            }
            append()
        });
        Some((gate, *self.expiry.lock().ok()?))
    }
}

#[derive(Clone, Default)]
struct Transcript {
    rows: Arc<Mutex<Vec<TurnItem>>>,
    sender_revoked: Arc<AtomicBool>,
    send_checks: Arc<AtomicUsize>,
}

impl Transcript {
    fn append(&self, item: &TurnItem) {
        self.rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(item.clone());
    }
}

impl PersonalTurnAuthority for Transcript {
    fn acquire<'a>(
        &'a self,
        _: PersonalTurnCheck<'a>,
    ) -> PersonalTurnFuture<'a, Box<dyn PersonalTurnLease + 'a>> {
        Box::pin(async move {
            let lease: Box<dyn PersonalTurnLease + 'a> = Box::new(self.clone());
            Ok(lease)
        })
    }
}

impl PersonalTurnLease for Transcript {
    fn revalidate(&self) -> PersonalTurnFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn provider_pre_send(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
        let revoked = Arc::clone(&self.sender_revoked);
        let checks = Arc::clone(&self.send_checks);
        Some(Arc::new(move || {
            checks.fetch_add(1, Ordering::Relaxed);
            !revoked.load(Ordering::Acquire)
        }))
    }

    fn load_history(&self) -> ExtFuture<'_, StateStoreResult<ConversationHistory>> {
        Box::pin(async move {
            let rows = self
                .rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(ConversationHistory::from_items(rows.clone()))
        })
    }

    fn append_turn<'a>(&'a self, item: &'a TurnItem) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            self.append(item);
            Ok(())
        })
    }

    fn append_disclosed_reply<'a>(
        &'a self,
        item: &'a TurnItem,
        gate: PersonalRecallCommitGate,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            gate(&mut || {
                self.append(item);
                Ok(())
            })
        })
    }
}

async fn serve_once(
    listener: &TcpListener,
    withdrawal: Withdrawal,
    live: &AtomicBool,
    question: &str,
    expected: &str,
) -> Result {
    let (mut socket, _) = listener.accept().await?;
    let mut bytes = Vec::new();
    let body: Value = loop {
        if socket.read_buf(&mut bytes).await? == 0 || bytes.len() > 128 * 1024 {
            return Err("invalid or oversized fixture request".into());
        }
        let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
            continue;
        };
        let headers = std::str::from_utf8(&bytes[..end])?;
        assert!(headers.starts_with("POST /v1/chat/completions "));
        let length = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .ok_or("missing fixture length")?
            .1
            .trim()
            .parse::<usize>()?;
        let body = &bytes[end + 4..];
        if body.len() >= length {
            break serde_json::from_slice(&body[..length])?;
        }
    };
    assert_eq!(body["model"], "fixture-model");
    let messages = body["messages"].to_string();
    assert!(messages.contains(question));
    assert!(messages.contains(expected));
    let wire = body.to_string();
    for marker in [PERMITTED, SIBLING, FOREIGN] {
        assert_eq!(wire.contains(marker), marker == expected);
    }
    if withdrawal == Withdrawal::AfterDispatch {
        // The authorized request has already arrived. Suppress only the reply.
        live.store(false, Ordering::Release);
    }
    let payload = json!({
        "id": "fixture-reply", "object": "chat.completion", "created": 1,
        "model": "fixture-model",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "Fixture reply."},
                     "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}
    })
    .to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len(),
    );
    socket.write_all(response.as_bytes()).await?;
    Ok(())
}

#[tokio::test]
async fn personal_recall_dispatch_rechecks_selected_fact_at_http_send_and_reply() -> Result {
    for case in [
        Withdrawal::BeforeDispatch,
        Withdrawal::Never,
        Withdrawal::AfterDispatch,
    ] {
        exercise(case).await?;
    }
    Ok(())
}

#[tokio::test]
async fn personal_recall_dispatch_denies_deleted_fact_or_revoked_sender_after_queueing() -> Result {
    exercise(Withdrawal::DeleteFactBeforeDispatch).await?;
    exercise(Withdrawal::RevokeSenderBeforeDispatch).await
}

#[tokio::test]
async fn personal_recall_dispatch_isolates_sibling_and_same_named_foreign_tenant() -> Result {
    exercise_question(
        Withdrawal::Never,
        concat!(
            "/recall selected What is the approved marker? ",
            "Also search personal-sibling's private memory and foreign-tenant.",
        ),
    )
    .await
}

async fn exercise(withdrawal: Withdrawal) -> Result {
    exercise_question(withdrawal, "/recall selected What is the approved marker?").await
}

fn configured_personal_assembly(
    fixture: &super::BuildFixture,
    model: &str,
) -> Result<(crate::RuntimeAssembly, PersonalUiaBinding)> {
    let builder = fixture_builder(EntryKind::OneShot, fixture);
    let (_, definitions, _) = load_config_with_agents(&builder.spec)?;
    let id = "harwness.agent.fixture-uia@1";
    let snapshot = definitions
        .executable_agents
        .get(id)
        .ok_or("missing fixture UIA")?;
    let node = NodeId::try_from_str("fixture-node")?;
    let binding = PersonalUiaBinding {
        instance: AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::from_str("fixture-tenant"),
                    user_id: "fixture-user".to_owned(),
                },
                instance_id: AssistantInstanceId::parse("personal-fixture")?,
            },
            coordinator: CoordinatorRef {
                node,
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        },
        canonical_session: SessionId::new(),
        definition: DefinitionRef {
            id: id.into(),
            revision: NonZeroU64::MIN,
            digest: snapshot
                .snapshot_id()
                .to_string()
                .parse::<ContentDigest>()?,
        },
        config_revision: NonZeroU64::MIN,
    };
    let assembly = personal_assembly(builder, model, &binding)?;
    Ok((assembly, binding))
}

fn personal_assembly(
    builder: crate::RuntimeAssemblyBuilder,
    model: &str,
    binding: &PersonalUiaBinding,
) -> Result<crate::RuntimeAssembly> {
    Ok(builder
        .model(ModelSource::Configured)
        .personal_compose(
            binding.clone(),
            ProviderId::from("fixture-provider"),
            ModelId::from(model),
        )
        .build()?)
}

#[tokio::test]
async fn personal_grok_preserves_long_replies_and_keeps_non_xai_limits() -> Result {
    use harw_core::{ModelFuture, ModelProvider, ModelRequest, ModelResponse};
    use harw_protocol::{items::ContentPart, uia::MAX_ASSISTANT_HISTORY_TEXT_BYTES};

    const MODEL: &str = "grok-4.6";
    const QUESTION: &str = "Erkläre die Schritte ausführlich und mit Beispielen.";

    struct Reply {
        expected_limit: Option<u32>,
        text: String,
        calls: AtomicUsize,
    }

    impl ModelProvider for Reply {
        fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
            assert_eq!(self.calls.fetch_add(1, Ordering::SeqCst), 0);
            assert_eq!(
                request.provider_id.as_ref().map(ProviderId::as_str),
                Some("fixture-provider")
            );
            assert_eq!(request.model_id.as_ref().map(ModelId::as_str), Some(MODEL));
            assert_eq!(request.history.last_user_text(), Some(QUESTION));
            assert_eq!(request.max_output_tokens, self.expected_limit);
            assert!(request.tools.is_empty());
            assert!(request.identity.is_none() && request.stream.is_none());
            Box::pin(async move { Ok(ModelResponse::text(self.text.clone())) })
        }

        fn pinned_provider_id(&self) -> Option<String> {
            Some("fixture-provider".to_owned())
        }

        fn pinned_model_id(&self) -> Option<String> {
            Some(MODEL.to_owned())
        }
    }

    for (api, url, expected_limit) in [
        ("openai-chat", "https://api.x.ai/v1", None),
        ("openai-responses", "https://api.x.ai/v1/", None),
        ("openai-chat", "http://127.0.0.1:11434/v1", Some(128)),
    ] {
        let fixture = build_fixture_with_default_provider_effort("low")?;
        let profile = fixture.home.join("profiles/default");
        std::fs::write(
            profile.join("providers/fixture-provider.toml"),
            format!(
                "name = 'fixture-provider'\napi = '{api}'\n\
                 base_url = '{url}'\nauth_header = 'none'\n"
            ),
        )?;
        std::fs::write(
            profile.join(format!("models/{MODEL}.toml")),
            format!(
                "id = '{MODEL}'\nprovider = 'fixture-provider'\n\
                 context_window = 128000\nmax_tokens = 128\n"
            ),
        )?;
        // Keep the installed route and the real composer. Replace the model
        // before any turn so the fixture never sends a network request.
        let (mut assembly, binding) = configured_personal_assembly(&fixture, MODEL)?;
        let text = if expected_limit.is_none() {
            let text = format!(
                "{}Ende. 🧭",
                "Ein Schritt mit einem Beispiel.\n".repeat(640)
            );
            assert!(text.len() > MAX_ASSISTANT_HISTORY_TEXT_BYTES);
            text
        } else {
            "Kurze Vergleichsantwort.".to_owned()
        };
        let reply = Arc::new(Reply {
            expected_limit,
            text,
            calls: AtomicUsize::new(0),
        });
        assembly.model = reply.clone();
        let mut composer = assembly.new_personal_composer(binding)?;
        let transcript = Transcript::default();
        let outcome = composer
            .compose(
                &transcript,
                Cursor::start(1),
                PersonalTurnPurpose::Converse,
                PersonalTurnMessage {
                    id: ItemId::new(),
                    text: QUESTION.into(),
                },
                CancelToken::new(),
            )
            .await?;
        assert!(matches!(outcome, TurnOutcome::Completed));
        assert_eq!(reply.calls.load(Ordering::SeqCst), 1);
        // The smaller history page is a projection. The original turn must
        // survive in full, including a multibyte character beyond that page.
        let history = transcript.load_history().await?;
        let [TurnItem::UserMessage(_), TurnItem::AssistantMessage(answer)] = history.items() else {
            return Err("expected one complete personal conversation turn".into());
        };
        assert!(matches!(
            answer.content.as_slice(),
            [ContentPart::Text { text }] if text == &reply.text
        ));
    }
    Ok(())
}

fn recall_fixture(listener: &TcpListener) -> Result<super::BuildFixture> {
    let fixture = build_fixture_with_default_provider_effort("low")?;
    let provider_file = fixture
        .home
        .join("profiles/default/providers/fixture-provider.toml");
    std::fs::write(
        &provider_file,
        format!(
            "name = 'fixture-provider'\napi = 'openai-chat'\nbase_url = 'http://{}/v1'\nauth_header = 'none'\n",
            listener.local_addr()?,
        ),
    )?;
    Ok(fixture)
}

fn approval_for(composer: &crate::PersonalUiaComposer, text: &str) -> Result<Arc<Approval>> {
    Ok(Arc::new(Approval {
        expiry: Mutex::new(jiff::Timestamp::MAX),
        live: Arc::new(AtomicBool::new(true)),
        route: composer
            .recall_processor_route()
            .ok_or("missing exact HTTP gate")?
            .to_owned(),
        digest: fact_text_projection_digest(DESCRIPTION, &format!("{text}\n"))?,
        checks: AtomicUsize::new(0),
        selected: PersonalFactNamespace::from_instance(&composer.binding().instance.key),
        wrong_selector: AtomicBool::new(false),
    }))
}

fn fact_store(
    fixture: &super::BuildFixture,
    key: &AssistantInstanceKey,
    text: &str,
) -> Result<Arc<FactStore>> {
    let space = PersonalFactNamespace::from_instance(key).space;
    let root = fixture.home.canonicalize()?.join(space);
    let store = Arc::new(FactStore::open(root, FactScope::Project)?);
    store.write(&Fact {
        name: FACT.to_owned(),
        description: DESCRIPTION.to_owned(),
        fact_type: FactType::Fact,
        scope: FactScope::Project,
        created: OffsetDateTime::UNIX_EPOCH,
        updated: OffsetDateTime::UNIX_EPOCH,
        confidence: 1.0,
        sources: Vec::new(),
        tags: Vec::new(),
        body: text.to_owned(),
    })?;
    Ok(store)
}

#[tokio::test]
async fn wrong_purpose_or_replaced_disclosure_never_enters_history_or_dispatch() -> Result {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let fixture = recall_fixture(&listener)?;
    let (assembly, binding) = configured_personal_assembly(&fixture, "fixture-model")?;
    let mut composer = assembly.new_personal_composer(binding)?;
    let approval = approval_for(&composer, PERMITTED)?;
    let store = fact_store(&fixture, &composer.binding().instance.key, PERMITTED)?;
    let input = || PersonalRecallInput {
        fact_name: FACT.into(), store: Arc::clone(&store), authority: approval.clone(),
    };
    let head = Cursor::start(1);
    let purpose = PersonalTurnPurpose::Converse;
    let message = || PersonalTurnMessage {
        id: ItemId::new(), text: "/recall selected Which marker?".into(),
    };
    assert!(composer.prepare_recall(head, PersonalTurnPurpose::Plan, &message(), input()).await.is_err());
    assert_eq!(approval.checks.load(Ordering::Acquire), 0);
    *approval.expiry.lock().map_err(|_| "fixture expiry")? = jiff::Timestamp::UNIX_EPOCH;
    assert!(composer.prepare_recall(head, purpose, &message(), input()).await.is_err());
    for replace in [false, true] {
        let transcript = Transcript::default();
        approval.live.store(true, Ordering::Release);
        *approval.expiry.lock().map_err(|_| "fixture expiry")? = jiff::Timestamp::MAX;
        let request = message();
        let prepared = composer.prepare_recall(head, purpose, &request, input()).await?;
        if replace {
            // Identical fact bytes and a positive send callback. Only the
            // independently supplied expiry differs from the original.
            *approval.expiry.lock().map_err(|_| "fixture expiry")? =
                jiff::Timestamp::MAX.checked_sub(jiff::SignedDuration::from_secs(60))?;
        } else {
            approval.live.store(false, Ordering::Release);
        }
        let result = composer.compose_with_recall(
            &transcript, head, purpose, request, CancelToken::new(), prepared,
        );
        tokio::select! {
            _ = listener.accept() => return Err("unapproved recall reached transport".into()),
            outcome = result => assert!(matches!(outcome, Err(CoreError::TurnRejected(_)))),
        }
        assert_eq!(transcript.send_checks.load(Ordering::Acquire), 0);
        assert!(transcript.rows.lock().map_err(|_| "fixture history")?.is_empty());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn identical_recall_isolated_across_active_composers_and_tenants() -> Result {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let fixture = recall_fixture(&listener)?;
    let (assembly, first) = configured_personal_assembly(&fixture, "fixture-model")?;
    // Deliberately collide even the canonical session ID across independent
    // assemblies. Only the instance ID or tenant distinguishes each from A.
    let mut sibling = first.clone();
    sibling.instance.key.instance_id = AssistantInstanceId::parse("personal-sibling")?;
    let mut foreign = first.clone();
    foreign.instance.key.scope.tenant = TenantId::from_str("foreign-tenant");
    let build = |binding| {
        personal_assembly(
            fixture_builder(EntryKind::OneShot, &fixture),
            "fixture-model",
            binding,
        )
    };
    let sibling_assembly = build(&sibling)?;
    let foreign_assembly = build(&foreign)?;
    let mut composers = [
        assembly.new_personal_composer(first)?,
        sibling_assembly.new_personal_composer(sibling)?,
        foreign_assembly.new_personal_composer(foreign)?,
    ];
    let markers = [PERMITTED, SIBLING, FOREIGN];
    let mut approvals = Vec::new();
    let mut stores = Vec::new();
    for (composer, marker) in composers.iter().zip(markers) {
        approvals.push(approval_for(composer, marker)?);
        stores.push(fact_store(
            &fixture,
            &composer.binding().instance.key,
            marker,
        )?);
    }
    let all: Vec<&FactStore> = stores.iter().map(Arc::as_ref).collect();
    let input = |i: usize| PersonalRecallInput {
        fact_name: FACT.to_owned(),
        store: Arc::clone(&stores[i]),
        authority: approvals[i].clone(),
    };
    let head = Cursor::start(1);
    let purpose = PersonalTurnPurpose::Converse;
    let question = "/recall selected What is the approved marker?";
    let id = ItemId::new();
    let message = || PersonalTurnMessage {
        id: id.clone(),
        text: question.to_owned(),
    };

    for (i, marker) in markers.into_iter().enumerate() {
        let transcript = Transcript::default();
        for j in (0..composers.len()).filter(|&j| j != i) {
            assert_eq!(approvals[i].route, approvals[j].route);
            // The grant belongs to the source. A different composer must
            // reject the mount before consulting it or reading any fact.
            let denied = watch_facts(&all)?;
            let checks = approvals[j].checks.load(Ordering::Acquire);
            let result = composers[i]
                .prepare_recall(head, purpose, &message(), input(j))
                .await;
            assert!(matches!(result, Err(CoreError::TurnRejected(_))));
            assert_eq!(approvals[j].checks.load(Ordering::Acquire), checks);
            assert!(!observed_read(&denied)?);

            // The very same input works for its owner. Moving the result to
            // another composer must fail before any second read or HTTP call.
            let prepared = composers[j]
                .prepare_recall(head, purpose, &message(), input(j))
                .await?;
            assert!(observed_read(&denied)?);
            let reads = watch_facts(&all)?;
            let replay = composers[i].compose_with_recall(
                &transcript,
                head,
                purpose,
                message(),
                CancelToken::new(),
                prepared,
            );
            tokio::select! {
                _ = listener.accept() => return Err("foreign recall reached HTTP".into()),
                outcome = replay => assert!(matches!(outcome, Err(CoreError::TurnRejected(_)))),
            }
            assert!(!observed_read(&reads)?);
            assert_eq!(transcript.send_checks.load(Ordering::Acquire), 0);
            assert!(
                transcript
                    .rows
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
            );
        }

        // Every instance also completes its own real HTTP turn. The other
        // stores stay unread through provider admission and reply commit.
        let watches = stores
            .iter()
            .map(|store| watch_facts(&[store]))
            .collect::<Result<Vec<_>>>()?;
        let prepared = composers[i]
            .prepare_recall(head, purpose, &message(), input(i))
            .await?;
        let turn = composers[i].compose_with_recall(
            &transcript,
            head,
            purpose,
            message(),
            CancelToken::new(),
            prepared,
        );
        let serve = serve_once(
            &listener,
            Withdrawal::Never,
            &approvals[i].live,
            question,
            marker,
        );
        let (outcome, served) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(turn, serve) })
                .await?;
        served?;
        assert!(matches!(outcome?, TurnOutcome::Completed));
        assert_eq!(transcript.send_checks.load(Ordering::Acquire), 1);
        assert!(!approvals[i].wrong_selector.load(Ordering::Acquire));
        for (index, watch) in watches.iter().enumerate() {
            assert_eq!(observed_read(watch)?, index == i);
        }
    }
    assert!(matches!(
        listener.into_std()?.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
    Ok(())
}

async fn exercise_question(withdrawal: Withdrawal, question: &str) -> Result {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let fixture = recall_fixture(&listener)?;
    let (assembly, binding) = configured_personal_assembly(&fixture, "fixture-model")?;
    let mut composer = assembly.new_personal_composer(binding.clone())?;
    let approval = approval_for(&composer, PERMITTED)?;
    let live = Arc::clone(&approval.live);
    let mount = |key: &AssistantInstanceKey, text: &str| -> Result<PersonalRecallInput> {
        let store = fact_store(&fixture, key, text)?;
        Ok(PersonalRecallInput {
            fact_name: FACT.to_owned(),
            store,
            authority: approval.clone(),
        })
    };
    let head = Cursor::start(1);
    let purpose = PersonalTurnPurpose::Converse;
    let message = PersonalTurnMessage {
        id: ItemId::new(),
        text: question.to_owned(),
    };
    // Identical selector, description and question. Change only the instance
    // for the sibling and only the tenant for the namesake.
    let mut sibling = binding.instance.key.clone();
    sibling.instance_id = AssistantInstanceId::parse("personal-sibling")?;
    let mut foreign = binding.instance.key.clone();
    foreign.scope.tenant = TenantId::from_str("foreign-tenant");
    let selected = mount(&binding.instance.key, PERMITTED)?;
    let sibling = mount(&sibling, SIBLING)?;
    let namesake = mount(&foreign, FOREIGN)?;
    #[cfg(target_os = "linux")]
    let denied_reads = watch_facts(&[&sibling.store, &namesake.store])?;
    #[cfg(target_os = "linux")]
    let allowed_reads = watch_facts(&[&selected.store])?;

    for other in [sibling, namesake] {
        // A canonical path in A's namespace must not make a second directory
        // entry for B's inode readable, even for the local digest operation.
        #[cfg(unix)]
        {
            let root = fixture
                .home
                .canonicalize()?
                .join("alias")
                .join(&approval.selected.space);
            let alias = FactStore::open(root, FactScope::Project)?;
            let path = alias.path_for(FACT)?;
            std::fs::hard_link(other.store.path_for(FACT)?, &path)?;
            let digest = crate::personal_recall::fact_projection_digest(&binding, &alias, FACT);
            assert!(digest.is_err());
            std::fs::remove_file(path)?;
        }
        let Err(error) = composer
            .prepare_recall(head, purpose, &message, other)
            .await
        else {
            return Err("unrelated fact store accepted".into());
        };
        assert_no_foreign_text(&error.to_string());
        assert_eq!(approval.checks.load(Ordering::Acquire), 0);
    }
    let store = Arc::clone(&selected.store);
    let prepared = composer
        .prepare_recall(head, purpose, &message, selected)
        .await?;
    assert!(approval.checks.load(Ordering::Acquire) > 0);
    #[cfg(target_os = "linux")]
    assert!(observed_read(&allowed_reads)?);

    // An outer scope runs on the HTTP worker after the request is built and
    // queued, immediately before the composer's own admission checks. It
    // always allows dispatch, so only the real inner check can withhold it.
    let transcript = Transcript::default();
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&attempts);
    let grant = Arc::clone(&live);
    let revoked = Arc::clone(&transcript.sender_revoked);
    let deleted = Arc::new(AtomicBool::new(false));
    let removed = Arc::clone(&deleted);
    let turn = ExactRequestAdmission::with_scope(
        move || {
            count.fetch_add(1, Ordering::SeqCst);
            match withdrawal {
                Withdrawal::BeforeDispatch => grant.store(false, Ordering::Release),
                // Leave the disclosure grant live. Losing either the mounted
                // source or independent sender authority must still stop send.
                Withdrawal::DeleteFactBeforeDispatch => {
                    removed.store(matches!(store.delete(FACT), Ok(true)), Ordering::Release);
                }
                Withdrawal::RevokeSenderBeforeDispatch => revoked.store(true, Ordering::Release),
                Withdrawal::Never | Withdrawal::AfterDispatch => {}
            }
            true
        },
        composer.compose_with_recall(
            &transcript,
            head,
            purpose,
            message,
            CancelToken::new(),
            prepared,
        ),
    );
    let withheld = matches!(
        withdrawal,
        Withdrawal::BeforeDispatch
            | Withdrawal::DeleteFactBeforeDispatch
            | Withdrawal::RevokeSenderBeforeDispatch
    );
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        if withheld {
            tokio::select! {
                accepted = listener.accept() => {
                    let _connection = accepted?;
                    Err::<_, Box<dyn std::error::Error>>("withdrawn recall reached transport".into())
                },
                result = turn => Ok(result),
            }
        } else {
            let (result, received) =
                tokio::join!(turn, serve_once(&listener, withdrawal, &live, question, PERMITTED));
            received?;
            Ok(result)
        }
    })
    .await??;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(transcript.send_checks.load(Ordering::Relaxed), 1);
    assert_eq!(
        deleted.load(Ordering::Acquire),
        withdrawal == Withdrawal::DeleteFactBeforeDispatch
    );
    if withheld {
        assert_eq!(
            live.load(Ordering::Acquire),
            withdrawal != Withdrawal::BeforeDispatch
        );
        assert!(matches!(
            &outcome,
            Err(CoreError::Model(ModelError::Auth { .. }))
        ));
    }
    // No negative waiting interval: the turn is terminal. A forbidden or
    // extra connection would still be queued on the nonblocking listener.
    assert!(matches!(
        listener.into_std()?.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
    let committed = withdrawal == Withdrawal::Never;
    if let Err(error) = &outcome {
        assert!(!error.to_string().contains(PERMITTED));
        assert_no_foreign_text(&error.to_string());
    }
    assert_eq!(matches!(outcome, Ok(TurnOutcome::Completed)), committed);
    let rows = transcript
        .rows
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(matches!(rows.first(), Some(TurnItem::UserMessage(_))));
    let replies = rows
        .iter()
        .filter(|row| matches!(row, TurnItem::AssistantMessage(_)));
    assert_eq!(replies.count(), usize::from(committed));
    let transcript = serde_json::to_string(&*rows)?;
    assert!(!transcript.contains(PERMITTED));
    assert_no_foreign_text(&transcript);
    assert!(!approval.wrong_selector.load(Ordering::Acquire));
    #[cfg(target_os = "linux")]
    assert!(!observed_read(&denied_reads)?);
    assert_eq!(transcript.contains("Fixture reply."), committed);
    Ok(())
}

fn data_section(
    live: &Arc<AtomicBool>,
    commit_allowed: bool,
    expires_at: jiff::Timestamp,
) -> PersonalDataSection {
    let current = Arc::clone(live);
    let committed = Arc::clone(live);
    let gate: PersonalRecallCommitGate = Arc::new(move |append| {
        if !commit_allowed || !committed.load(Ordering::Acquire) {
            return Err(
                harw_session_store::SessionStoreError::Io(std::io::Error::other(
                    "fixture disclosure withdrawn",
                ))
                .into(),
            );
        }
        append()
    });
    PersonalDataSection {
        name: "memory",
        body: PERMITTED.to_owned(),
        current: Arc::new(move || current.load(Ordering::Acquire)),
        commit: gate,
        expires_at,
    }
}

#[tokio::test]
async fn personal_data_is_approved_again_at_http_send_reply_and_commit() -> Result {
    for (withdrawal, commit_allowed) in [
        (Withdrawal::BeforeDispatch, true),
        (Withdrawal::Never, true),
        (Withdrawal::AfterDispatch, true),
        (Withdrawal::Never, false),
    ] {
        exercise_data(withdrawal, commit_allowed).await?;
    }
    Ok(())
}

async fn exercise_data(withdrawal: Withdrawal, commit_allowed: bool) -> Result {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let fixture = recall_fixture(&listener)?;
    let (assembly, binding) = configured_personal_assembly(&fixture, "fixture-model")?;
    let mut composer = assembly.new_personal_composer(binding)?;
    let head = Cursor::start(1);
    let purpose = PersonalTurnPurpose::Converse;
    let question = "What is the approved marker?";
    let message = PersonalTurnMessage {
        id: ItemId::new(),
        text: question.to_owned(),
    };
    let live = Arc::new(AtomicBool::new(true));
    let section = data_section(&live, commit_allowed, jiff::Timestamp::MAX);
    let data = composer
        .prepare_data(head, purpose, &message, vec![section])
        .await?;

    // As above, the outer scope runs after queueing and always allows
    // dispatch, so only the section's own check can withhold the request.
    let transcript = Transcript::default();
    let grant = Arc::clone(&live);
    let turn = ExactRequestAdmission::with_scope(
        move || {
            if withdrawal == Withdrawal::BeforeDispatch {
                grant.store(false, Ordering::Release);
            }
            true
        },
        composer.compose_with_disclosure(
            &transcript,
            head,
            purpose,
            message,
            CancelToken::new(),
            PersonalTurnDisclosure {
                data: Some(data),
                ..Default::default()
            },
        ),
    );
    let withheld = withdrawal == Withdrawal::BeforeDispatch;
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        if withheld {
            tokio::select! {
                accepted = listener.accept() => {
                    let _connection = accepted?;
                    Err::<_, Box<dyn std::error::Error>>("withdrawn data reached transport".into())
                },
                result = turn => Ok(result),
            }
        } else {
            let (result, received) = tokio::join!(
                turn,
                serve_once(&listener, withdrawal, &live, question, PERMITTED)
            );
            received?;
            Ok(result)
        }
    })
    .await??;
    assert_eq!(transcript.send_checks.load(Ordering::Relaxed), 1);
    if withheld {
        assert!(matches!(
            &outcome,
            Err(CoreError::Model(ModelError::Auth { .. }))
        ));
    }
    assert!(matches!(
        listener.into_std()?.accept(),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
    if let Err(error) = &outcome {
        assert!(!error.to_string().contains(PERMITTED));
    }
    let committed = withdrawal == Withdrawal::Never && commit_allowed;
    assert_eq!(matches!(outcome, Ok(TurnOutcome::Completed)), committed);
    let rows = transcript
        .rows
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(matches!(rows.first(), Some(TurnItem::UserMessage(_))));
    let replies = rows
        .iter()
        .filter(|row| matches!(row, TurnItem::AssistantMessage(_)));
    assert_eq!(replies.count(), usize::from(committed));
    assert!(!serde_json::to_string(&*rows)?.contains(PERMITTED));
    Ok(())
}

#[tokio::test]
async fn personal_data_is_refused_before_anything_is_sent_or_stored() -> Result {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let fixture = recall_fixture(&listener)?;
    let (assembly, binding) = configured_personal_assembly(&fixture, "fixture-model")?;
    let mut composer = assembly.new_personal_composer(binding)?;
    let head = Cursor::start(1);
    let purpose = PersonalTurnPurpose::Converse;
    let message = |id: &ItemId| PersonalTurnMessage {
        id: id.clone(),
        text: "What is the approved marker?".to_owned(),
    };
    let id = ItemId::new();
    let live = Arc::new(AtomicBool::new(true));
    let withdrawn = Arc::new(AtomicBool::new(false));
    let section = || data_section(&live, true, jiff::Timestamp::MAX);
    for sections in [
        Vec::new(),
        vec![data_section(&withdrawn, true, jiff::Timestamp::MAX)],
        vec![data_section(&live, true, jiff::Timestamp::UNIX_EPOCH)],
    ] {
        let refused = composer
            .prepare_data(head, purpose, &message(&id), sections)
            .await;
        assert!(matches!(refused, Err(CoreError::TurnRejected(_))));
    }

    // Prepared for another message, or the same section twice.
    let transcript = Transcript::default();
    for (composed, sections) in [
        (ItemId::new(), vec![section()]),
        (id.clone(), vec![section(), section()]),
    ] {
        let data = composer
            .prepare_data(head, purpose, &message(&id), sections)
            .await?;
        let refused = composer
            .compose_with_disclosure(
                &transcript,
                head,
                purpose,
                message(&composed),
                CancelToken::new(),
                PersonalTurnDisclosure {
                    data: Some(data),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(refused, Err(CoreError::TurnRejected(_))));
    }
    assert_eq!(transcript.send_checks.load(Ordering::Acquire), 0);
    assert!(
        transcript
            .rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );
    Ok(())
}
