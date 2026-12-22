//! Public SDK over real Tor and NodeTransport. A disposable application
//! fixture runs the local echo provider, syncs one pair, then drops the
//! socket before writing the submit response. New visits see a higher epoch.

use std::{
    convert::Infallible,
    fs::{self, File},
    future::{Ready, ready},
    io::Write as _,
    num::{NonZeroU16, NonZeroU64},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use harw_core::{ConversationHistory, EchoModelProvider, ModelProvider, ModelRequest};
use harw_extension_api::LoadedInstructions;
use harw_node_transport::{UpgradedIo, node_key_fingerprint, owner_process_channel_binding_of};
use harw_protocol::{
    channel::{
        ASSISTANT_DISCOVERY_FEATURE, ASSISTANT_HISTORICAL_RECEIPT_FEATURE,
        ASSISTANT_HISTORY_FEATURE, ASSISTANT_HISTORY_OBSERVATION_FEATURE,
        ASSISTANT_HISTORY_PART_FEATURE, ASSISTANT_PRESENTATION_FEATURE,
        ASSISTANT_SUBMIT_CANCEL_FEATURE, ASSISTANT_SUBMIT_FEATURE, ASSISTANT_SUBMIT_STATUS_FEATURE,
        AssistantPresentationRequest, CLIENT_ASSISTANT_PATH, CLIENT_ASSISTANT_SUBPROTOCOL,
        CLIENT_ONION_SERVICE, ONION_LOCATOR_GENERATION_HEADER, ONION_PUBLICATION_GENERATION_HEADER,
        ONION_SERVICE_HEADER,
    },
    methods::{
        METHOD_ASSISTANT_DISCOVERY, METHOD_ASSISTANT_HISTORY, METHOD_ASSISTANT_HISTORY_PART,
        METHOD_ASSISTANT_PRESENTATION, METHOD_ASSISTANT_SUBMIT, METHOD_ASSISTANT_SUBMIT_STATUS,
        METHOD_SESSION_HELLO,
    },
    session_wire::{ClientCaps, HelloAck, HelloParams, SESSION_WIRE_MINOR},
    uia::{
        AssistantHistoryMessage, AssistantHistoryPage, AssistantHistoryPart as WirePart,
        AssistantHistoryPartRequest, AssistantHistoryRequest, AssistantHistoryRole,
        AssistantPresentationSnapshot, AssistantSubmitProof, AssistantSubmitRequest,
        AssistantSubmitStatusReply, AssistantSubmitStatusRequest, MAX_ASSISTANT_HISTORY_TEXT_BYTES,
    },
};
use harw_session_ws::{
    WebSocketStream, WsLimits,
    codec::{Inbound, decode, encode_response, ok_response},
    upgrade,
};
use harw_types::ContentDigest;
use harwness_sdk::{
    AssistantHistoryPart, AssistantHistoryPartCursor, AssistantSubmitOutcome,
    AssistantSubmitStatus, DiscoveryLimit, DiscoveryPage, DiscoveryRequest, PersonalUiaSelection,
    RemoteCallErrorKind, SdkError,
};
use http_body_util::Full;
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::HeaderValue,
};
use serde_json::json;
use tokio::net::TcpListener;

use super::{Publisher, TestResult, fixture};

const SERVER: &str = "sdk-recovery";
const MESSAGE: &str = "One fixture turn";
const REPLY: &str = "One fixture answer";

fn long_reply() -> String {
    // Two full UTF-8 segments followed by a short final segment.
    let first = "ü".repeat(MAX_ASSISTANT_HISTORY_TEXT_BYTES / 2);
    let second = "λ".repeat(MAX_ASSISTANT_HISTORY_TEXT_BYTES / 2);
    format!("{first}{second}{REPLY}")
}

type Pair = [AssistantHistoryMessage; 2];
type Record = (String, ContentDigest, Pair);

struct Owner {
    initial: AssistantPresentationSnapshot,
    device_key: [u8; 32],
    record: PathBuf,
    submits: AtomicUsize,
    model_calls: AtomicUsize,
    status_reads: AtomicUsize,
    offer_parts: AtomicBool,
    part_reads: AtomicUsize,
}

impl Owner {
    fn view(&self) -> TestResult<AssistantPresentationSnapshot> {
        let mut view = self.initial.clone();
        if self.record.is_file() {
            view.instance.coordinator.epoch = NonZeroU64::new(2).ok_or("epoch")?;
        }
        Ok(view)
    }

    fn load(&self) -> TestResult<Record> {
        Ok(serde_json::from_slice(&fs::read(&self.record)?)?)
    }

    async fn commit(&self, submit: AssistantSubmitRequest) -> TestResult {
        submit.validate()?;
        assert_eq!(submit.text, MESSAGE);
        let mut history = ConversationHistory::new();
        let user = history.push_user_text(submit.text.clone());
        let request = ModelRequest::new(
            LoadedInstructions {
                system_prompt: String::new(),
                fragments: Vec::new(),
            },
            Vec::new(),
            history.clone(),
            Vec::new(),
        );
        self.model_calls.fetch_add(1, Ordering::SeqCst);
        let response = EchoModelProvider::new(long_reply())
            .respond(request)
            .await?;
        let text = response.message.ok_or("missing fixture answer")?;
        let pair = [
            AssistantHistoryMessage {
                id: user,
                role: AssistantHistoryRole::User,
                text: submit.text,
                truncated: false,
            },
            AssistantHistoryMessage {
                id: history.push_assistant_text(text.clone(), None),
                role: AssistantHistoryRole::Assistant,
                text,
                truncated: false,
            },
        ];
        let record = (
            submit.request_id,
            ContentDigest::of(pair[0].text.as_bytes()),
            pair,
        );
        let mut file = File::create_new(&self.record)?;
        file.write_all(&serde_json::to_vec(&record)?)?;
        file.sync_all()?;
        Ok(())
    }

    async fn serve(&self, mut ws: WebSocketStream<UpgradedIo>, limits: WsLimits) -> TestResult {
        let first = ws.next().await.ok_or("missing hello")??;
        let Inbound::Request(hello) = decode(first, &limits)? else {
            return Err("missing hello request".into());
        };
        assert_eq!(hello.method, METHOD_SESSION_HELLO);
        let params: HelloParams = serde_json::from_value(hello.params)?;
        let features = &params.features;
        let chat = features.as_slice()
            == [
                ASSISTANT_HISTORY_FEATURE,
                ASSISTANT_SUBMIT_FEATURE,
                ASSISTANT_HISTORY_PART_FEATURE,
                ASSISTANT_HISTORY_OBSERVATION_FEATURE,
                ASSISTANT_SUBMIT_CANCEL_FEATURE,
            ];
        let reader = features.as_slice()
            == [
                ASSISTANT_HISTORY_FEATURE,
                ASSISTANT_HISTORY_PART_FEATURE,
                ASSISTANT_HISTORY_OBSERVATION_FEATURE,
            ];
        let discovery =
            features.as_slice() == [ASSISTANT_PRESENTATION_FEATURE, ASSISTANT_DISCOVERY_FEATURE];
        let status = features.as_slice()
            == [
                ASSISTANT_SUBMIT_STATUS_FEATURE,
                ASSISTANT_HISTORICAL_RECEIPT_FEATURE,
            ];
        assert!(chat || reader || discovery || status);
        let granted = ClientCaps {
            steer: chat,
            ..ClientCaps::OBSERVE
        };
        assert_eq!(params.requested_caps, Some(granted));
        let view = self.view()?;
        let parts = (chat || reader) && self.offer_parts.load(Ordering::SeqCst);
        let mut ack = HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: params.features,
            host_epoch: view.instance.coordinator.epoch.get(),
            granted,
        };
        if chat {
            // This older server cannot stop a running submission.
            assert_eq!(
                ack.features.pop().as_deref(),
                Some(ASSISTANT_SUBMIT_CANCEL_FEATURE)
            );
        }
        if chat || reader {
            // This fixture returns the original page shape with no record times.
            assert_eq!(
                ack.features.pop().as_deref(),
                Some(ASSISTANT_HISTORY_OBSERVATION_FEATURE)
            );
        }
        if (chat || reader) && !parts {
            // A legacy peer acknowledges only the exact original feature set.
            assert_eq!(
                ack.features.pop().as_deref(),
                Some(ASSISTANT_HISTORY_PART_FEATURE)
            );
        }
        ws.send(encode_response(&ok_response(
            hello.id,
            serde_json::to_value(ack)?,
        ))?)
        .await?;

        let mut proof = None;
        while let Some(Ok(message)) = ws.next().await {
            let Inbound::Request(call) = decode(message, &limits)? else {
                continue;
            };
            let result = match call.method.as_str() {
                METHOD_ASSISTANT_DISCOVERY if discovery => {
                    assert_eq!(call.params, json!({"limit": 1}));
                    serde_json::to_value(DiscoveryPage {
                        entries: vec![view.clone()],
                        next: None,
                    })?
                }
                METHOD_ASSISTANT_PRESENTATION if discovery => {
                    let query: AssistantPresentationRequest = serde_json::from_value(call.params)?;
                    assert!(query.instance_id == view.instance.key.instance_id);
                    serde_json::to_value(&view)?
                }
                METHOD_ASSISTANT_HISTORY if chat || reader => {
                    let query: AssistantHistoryRequest = serde_json::from_value(call.params)?;
                    query.validate()?;
                    assert!(query.instance_id == view.instance.key.instance_id);
                    assert_eq!(query.config_revision, view.config_revision);
                    assert!(query.before.is_none() && query.limit.get() >= 2);
                    let messages = if self.record.is_file() {
                        let [user, mut assistant] = self.load()?.2;
                        assistant.text.truncate(MAX_ASSISTANT_HISTORY_TEXT_BYTES);
                        assistant.truncated = true;
                        vec![user, assistant]
                    } else {
                        Vec::new()
                    };
                    if chat && messages.is_empty() {
                        proof = Some(AssistantSubmitProof::from_opaque_digest(ContentDigest::of(
                            b"single fixture proof",
                        )));
                    }
                    serde_json::to_value(AssistantHistoryPage {
                        instance: view.instance.clone(),
                        config_revision: view.config_revision,
                        messages,
                        next: None,
                        submit_proof: proof,
                    })?
                }
                METHOD_ASSISTANT_HISTORY_PART if parts => {
                    self.part_reads.fetch_add(1, Ordering::SeqCst);
                    let query: AssistantHistoryPartRequest = serde_json::from_value(call.params)?;
                    let [_, assistant] = self.load()?.2;
                    assert!(query.instance_id == view.instance.key.instance_id);
                    assert_eq!(query.config_revision, view.config_revision);
                    assert_eq!(query.item_id, assistant.id);
                    assert_eq!(query.role, assistant.role);
                    let start = usize::try_from(query.offset)?;
                    let size = MAX_ASSISTANT_HISTORY_TEXT_BYTES;
                    assert!(start == size || start == 2 * size);
                    let end = (start + size).min(assistant.text.len());
                    serde_json::to_value(WirePart {
                        instance: view.instance.clone(),
                        config_revision: view.config_revision,
                        item_id: query.item_id,
                        role: query.role,
                        offset: query.offset,
                        text: assistant.text[start..end].to_owned(),
                        has_more: end < assistant.text.len(),
                    })?
                }
                METHOD_ASSISTANT_SUBMIT => {
                    self.submits.fetch_add(1, Ordering::SeqCst);
                    let submit: AssistantSubmitRequest = serde_json::from_value(call.params)?;
                    assert!(chat && submit.instance_id == view.instance.key.instance_id);
                    assert_eq!(submit.config_revision, view.config_revision);
                    assert!(Some(submit.proof) == proof.take());
                    self.commit(submit).await?;
                    // No submit ACK or replacement result reaches this socket.
                    return Ok(());
                }
                METHOD_ASSISTANT_SUBMIT_STATUS if status => {
                    self.status_reads.fetch_add(1, Ordering::SeqCst);
                    let query: AssistantSubmitStatusRequest = serde_json::from_value(call.params)?;
                    query.validate()?;
                    let (id, digest, [user, assistant]) = self.load()?;
                    assert!(query.instance == view.instance);
                    assert_eq!(query.config_revision, view.config_revision);
                    assert_eq!(query.request_id, id);
                    let witness = query.historical.ok_or("missing original witness")?;
                    assert_eq!(
                        witness.original_epoch,
                        self.initial.instance.coordinator.epoch
                    );
                    assert!(witness.text_digest == digest);
                    serde_json::to_value(AssistantSubmitStatusReply {
                        instance: query.instance,
                        config_revision: query.config_revision,
                        request_id: query.request_id,
                        status: AssistantSubmitStatus::Completed {
                            user_message: user.id,
                            assistant_message: assistant.id,
                        },
                    })?
                }
                _ => return Err("unexpected Assistant method on this visit".into()),
            };
            ws.send(encode_response(&ok_response(call.id, result))?)
                .await?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Endpoint(Arc<Owner>);

impl tower_service::Service<Request<Incoming>> for Endpoint {
    type Response = Response<Full<Bytes>>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        let owner = Arc::clone(&self.0);
        if !owner_process_channel_binding_of(&request).is_some_and(|binding| {
            binding.is_live()
                && !binding.is_dialer()
                && binding.peer().node_id.as_str() == "sdk-device"
                && binding.verified_peer_key_fingerprint() == Some(owner.device_key)
        }) {
            let mut denied = Response::new(Full::new(Bytes::new()));
            *denied.status_mut() = StatusCode::FORBIDDEN;
            return ready(Ok(denied));
        }
        let limits = WsLimits::default();
        let upgraded = upgrade::upgrade_server_for(
            request,
            limits.tungstenite_config(),
            CLIENT_ASSISTANT_PATH,
            CLIENT_ASSISTANT_SUBPROTOCOL,
            move |ws| async move {
                owner
                    .serve(ws, limits)
                    .await
                    .expect("fixture Assistant RPC");
            },
        );
        let response = match upgraded {
            Ok(response) => {
                let mut response = response.map(|_| Full::new(Bytes::new()));
                // Test publication metadata. The SDK still verifies both
                // the Onion locator and the authenticated server key.
                for (name, value) in [
                    (ONION_SERVICE_HEADER, CLIENT_ONION_SERVICE),
                    (ONION_LOCATOR_GENERATION_HEADER, "1"),
                    (ONION_PUBLICATION_GENERATION_HEADER, "1"),
                ] {
                    response
                        .headers_mut()
                        .insert(name, HeaderValue::from_static(value));
                }
                response
            }
            Err(error) => upgrade::rejection_response(&error),
        };
        ready(Ok(response))
    }
}

#[ignore = "requires a Tor publisher on PATH and the live Tor network"]
#[tokio::test(flavor = "multi_thread")]
async fn lost_submit_ack_recovers_the_same_pair_after_reauthorization() -> TestResult {
    let root = tempfile::tempdir()?;
    let (server, key) = fixture::authenticated_server(SERVER, 11)?;
    let pin = node_key_fingerprint(&key).ok_or("server pin")?;
    let initial: AssistantPresentationSnapshot = serde_json::from_value(json!({
        "instance": {
            "key": {
                "scope": {
                    "issuer": SERVER, "issuer_key_fingerprint": pin,
                    "tenant": "fixture-tenant", "user_id": "fixture-owner",
                },
                "instance_id": "fixture-assistant",
            },
            "coordinator": {"node": SERVER, "key_fingerprint": pin, "epoch": 1},
        },
        "display_name": "SDK recovery fixture", "config_revision": 1,
        "definition": {"id": "fixture", "revision": 1, "digest": "ab".repeat(32)},
        "availability": "available", "last_verified_unix": 1, "capabilities": ["discover"],
    }))?;
    let owner = Arc::new(Owner {
        initial,
        device_key: node_key_fingerprint(&fixture::client_key(1)?).ok_or("device pin")?,
        record: root.path().join("committed.json"),
        submits: AtomicUsize::new(0),
        model_calls: AtomicUsize::new(0),
        status_reads: AtomicUsize::new(0),
        offer_parts: AtomicBool::new(false),
        part_reads: AtomicUsize::new(0),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut publisher = Publisher::launch([listener.local_addr()?])?;
    let endpoint = Endpoint(Arc::clone(&owner));
    let (stop, closed) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(async move {
        server
            .serve_upgradable(listener, endpoint, async move {
                let _ = closed.await;
            })
            .await
    });
    let profile = fixture::profile(SERVER, &key, None, Some(&publisher.address(0).await?))?;
    let context = fixture::context(1, 1, std::slice::from_ref(&profile))?
        .with_onion_storage(root.path().join("state"), root.path().join("cache"));
    let client = context.assistant_presentation(&profile)?;

    // Only discovery can retry while the publisher introduces the service.
    let mut selection = PersonalUiaSelection::default();
    let request = DiscoveryRequest {
        cursor: None,
        limit: DiscoveryLimit::try_from(1)?,
    };
    let page = tokio::time::timeout(Duration::from_secs(420), async {
        loop {
            match client.discover(&request).await {
                Err(SdkError::RemoteConnect(error)) if error.is_retryable() => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                result => return result,
            }
        }
    })
    .await??;
    assert!(page.next.is_none());
    let [row] = page.entries.as_slice() else {
        return Err("expected one discoverable assistant".into());
    };
    assert!(row == &owner.initial);
    assert!(selection.selected_ref().is_none());
    let snapshot = client.presentation(&row.instance).await?;
    selection.select(snapshot)?;
    let limit = NonZeroU16::new(4).ok_or("page limit")?;
    let mut chat = client.open_conversation(&selection).await?;
    let empty = chat.page_with_parts(None, limit).await?;
    assert!(empty.can_submit && empty.history.messages.is_empty());
    assert!(empty.history.continuations.is_empty());
    let intent = chat.prepare_submit(MESSAGE)?;
    let mut receipt = intent.receipt_handle();
    let stale = receipt.clone();
    assert!(matches!(
        chat.submit_prepared(intent).await?,
        AssistantSubmitOutcome::RefreshRequired
    ));
    drop(chat);
    assert!(receipt.is_recoverable() && !receipt.has_owner_work_reference());
    let before = fs::read(&owner.record)?;

    // A second selection cannot adopt the original in-memory receipt, even
    // with an identical presentation. Leave the actual request recoverable.
    let mut other = PersonalUiaSelection::default();
    other.select(owner.initial.clone())?;
    let mut foreign = receipt.clone();
    assert!(matches!(
        client
            .recover_submit_after_restart(&mut other, &mut foreign)
            .await,
        Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))
    ));
    assert!(receipt.is_recoverable());
    assert_eq!(owner.status_reads.load(Ordering::SeqCst), 0);

    // The pinned coordinator has advanced. The status reader must not
    // silently rewrite the old request or send anything to the new epoch.
    assert!(matches!(
        client.lookup_submit_receipt(&selection, &receipt).await,
        Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))
    ));
    assert!(receipt.is_recoverable());
    assert_eq!(owner.status_reads.load(Ordering::SeqCst), 0);
    let status = client
        .recover_submit_after_restart(&mut selection, &mut receipt)
        .await?;
    assert!(!stale.is_recoverable());
    assert!(receipt.is_recoverable());
    assert!(!receipt.has_owner_work_reference());
    assert!(receipt.export_owner_work_reference().is_err());
    assert!(selection.selected_ref() == Some(&owner.view()?.instance));
    assert!(client.lookup_submit_receipt(&selection, &receipt).await? == status);
    let AssistantSubmitStatus::Completed {
        user_message,
        assistant_message,
    } = status
    else {
        return Err("missing recovered pair".into());
    };

    let history = client.open_history(&selection).await?;
    let page = history.page_with_parts(None, limit).await?;
    let [user, assistant] = page.messages.as_slice() else {
        return Err("expected exactly one committed pair".into());
    };
    assert!(page.next.is_none());
    assert_eq!(user.id, user_message);
    assert_eq!(assistant.id, assistant_message);
    assert_eq!(user.role, AssistantHistoryRole::User);
    assert_eq!(assistant.role, AssistantHistoryRole::Assistant);
    assert_eq!(user.text, MESSAGE);
    assert!(assistant.truncated);
    assert_eq!(assistant.text.len(), MAX_ASSISTANT_HISTORY_TEXT_BYTES);
    assert!(matches!(page.continuations.as_slice(), [None, None]));
    assert_eq!(owner.part_reads.load(Ordering::SeqCst), 0);
    drop(history);

    // Only new visits negotiate parts. The original submit remains consumed.
    owner.offer_parts.store(true, Ordering::SeqCst);
    let history = client.open_history(&selection).await?;
    let extended = history.page_with_parts(None, limit).await?;
    assert!(extended.messages == page.messages && extended.next.is_none());
    let [None, Some(cursor)] = extended.continuations.as_slice() else {
        return Err("only the truncated reply may have a continuation".into());
    };
    let cursor: &AssistantHistoryPartCursor = cursor;
    let middle: AssistantHistoryPart = history.history_part(cursor).await?;
    assert_eq!(middle.message.id, assistant_message);
    assert_eq!(middle.message.role, assistant.role);
    assert!(middle.message.truncated);
    let last = history
        .history_part(middle.next.as_ref().ok_or("tail")?)
        .await?;
    assert!(!last.message.truncated && last.next.is_none());
    assert_eq!(last.message.id, assistant_message);
    assert_eq!(last.message.text, REPLY);
    assert_eq!(
        format!(
            "{}{}{}",
            assistant.text, middle.message.text, last.message.text
        ),
        long_reply()
    );
    drop(history);

    let mut chat = client.open_conversation(&selection).await?;
    let latest = chat.page_with_parts(None, limit).await?;
    assert!(!latest.can_submit && !chat.can_submit());
    assert!(matches!(
        chat.history_part(cursor).await,
        Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))
    ));
    let [None, Some(own)] = latest.history.continuations.as_slice() else {
        return Err("missing conversation cursor".into());
    };
    let segment = chat.history_part(own).await?;
    assert!(segment.message == middle.message && segment.next.is_some());
    assert!(!chat.can_submit());
    assert_eq!(owner.part_reads.load(Ordering::SeqCst), 3);
    drop(chat);
    assert_eq!(owner.submits.load(Ordering::SeqCst), 1);
    assert_eq!(owner.model_calls.load(Ordering::SeqCst), 1);
    assert_eq!(owner.status_reads.load(Ordering::SeqCst), 2);
    assert_eq!(fs::read(&owner.record)?, before);
    let mut changed = owner.view()?;
    changed.definition.digest = ContentDigest::of(b"replacement definition");
    selection.select(changed)?;
    assert!(!receipt.is_recoverable());
    assert!(matches!(
        client.lookup_submit_receipt(&selection, &receipt).await,
        Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))
    ));
    assert_eq!(owner.status_reads.load(Ordering::SeqCst), 2);
    selection.clear();
    drop(stop);
    serving.await??;
    Ok(())
}
