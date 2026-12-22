//! Loopback verification of the scoped memory policy and exact model dispatch.
//! The compositor fixture supplies a transcript lease. The separate TCP
//! assertion confirms that such a test does not mint a Client Onion admission.

mod history_reuse;

use harw_core::{
    ConversationHistory, InMemoryStateStore, StateStore,
    cancel::CancelToken,
    state_store::StateStoreResult,
    turn_loop::{PersonalTurnPurpose, TurnOutcome},
};
use harw_extension_api::ExtFuture;
use harw_local_host::build_personal_uia_composer;
use harw_node_transport::{NodeTransportClient, UpgradeError, empty_body};
use harw_protocol::{Cursor, channel::ClientChannel, items::TurnItem};
use harw_runtime::{
    ModelSource, PersonalContextDisclosure, PersonalTurnAuthority, PersonalTurnCheck,
    PersonalTurnFuture, PersonalTurnLease, PersonalTurnMessage, RuntimeError,
    personal_persona::{
        PersonalPersonaApproval, PersonalPersonaCheck, PersonalPersonaDisclosureAuthority,
    },
    personal_recall::{
        CurrentFactAccess, PersonalRecallAuthority, PersonalRecallCheck, PersonalRecallCommitGate,
        PersonalRecallInput, PersonalRecallSendCheck, ProcessorDestination,
        RemoteProcessingAuthority,
    },
};
use harw_session_host::{AssistantGrantAuthority, HostError, membership::VerifiedUserMembership};
use harw_types::ItemId;

use crate::personal_uia_memory::{MemoryRecord, RecallDirectory};

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn personal_recall_rechecks_the_exact_fact_before_model_dispatch_without_tor() -> TestResult {
    let fixture = run_local_fixture(RevokeAt::BeforeCompose);
    tokio::time::timeout(Duration::from_secs(30), Box::pin(fixture)).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn personal_recall_withholds_http_when_device_grant_is_revoked_at_dispatch() -> TestResult {
    let fixture = run_local_fixture(RevokeAt::Dispatch);
    tokio::time::timeout(Duration::from_secs(30), Box::pin(fixture)).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_recall_reuses_the_committed_reply_without_reading_the_fact() -> TestResult {
    let fixture = run_local_fixture(RevokeAt::AfterEcho);
    tokio::time::timeout(Duration::from_secs(30), Box::pin(fixture)).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn combined_recall_reply_requires_both_current_disclosures() -> TestResult {
    for expiry in [Expiry::Neither, Expiry::Persona, Expiry::Recall] {
        let fixture = run_local_fixture(RevokeAt::CombinedReply(expiry));
        tokio::time::timeout(Duration::from_secs(30), Box::pin(fixture)).await??;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_personal_reply_binds_each_wire_part_to_the_current_read_grant() -> TestResult {
    let fixture = run_local_fixture(RevokeAt::BetweenHistoryParts);
    tokio::time::timeout(Duration::from_secs(30), Box::pin(fixture)).await?
}

#[derive(Clone, Copy)]
enum Expiry {
    Neither,
    Persona,
    Recall,
}

enum RevokeAt {
    BeforeCompose,
    AfterEcho,
    Dispatch,
    BetweenHistoryParts,
    CombinedReply(Expiry),
}

async fn run_local_fixture(revoke_at: RevokeAt) -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile = harw_home::profile_dir(&home, &harw_home::active_profile_name(&home))?;
    if profile != home.join("profiles/default") {
        return Err("recall fixture needs the default profile and no HARW_PROFILE override".into());
    }
    let mut model = LoopbackModel::start().await?;
    write_model_profile(&home, &profile, model.address)?;

    let gateway = wrapped_node("local-recall-gateway", 40)?;
    let phone = wrapped_node("local-recall-phone", 41)?;
    let other_phone = wrapped_node("local-recall-other-phone", 42)?;
    let tenant = TenantId::try_from_str("local-recall-tenant")?;
    let phone_device = DeviceId::try_from_str("local-recall-phone")?;
    let other_device = DeviceId::try_from_str("local-recall-other-phone")?;
    let mut config = RemoteServeConfig::new(
        &profile.join(crate::session_serve::STATE_DIR_NAME),
        &home,
        &profile,
    );
    let remote = config.remote_dir();
    private_dir(&remote)?;
    let (pins, pin_text) = enroll_devices(
        &remote,
        &tenant,
        &[
            (&phone, phone_device.clone(), OWNER, 1),
            (&other_phone, other_device.clone(), OWNER, 2),
        ],
    )?;
    config.peer_pins_digest = Some(*blake3::hash(pin_text.as_bytes()).as_bytes());
    let state = remote.join(STORE);
    for path in [
        &state,
        &state.join("catalog"),
        &state.join("grants"),
        &state.join("transcripts"),
    ] {
        private_dir(path)?;
    }
    let (resolved, record) = publish_catalog(&home, &profile, &state, &gateway, &tenant)?;
    fixture_key(
        &remote.join(CONFIG_FILE),
        &serde_json::to_vec(&Config {
            version: 1,
            owner: record.instance.scope.clone(),
            instance: record.instance.instance_id.clone(),
        })?,
    )?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let ingress = start_remote_composed(
        &config,
        None,
        Arc::new(NoopDriver),
        None,
        gateway.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(pins)),
        Some(listener),
    )
    .await?;

    let exercise = async {
        assert!(ingress.host.persistent_uia_presentation_available());
        let epoch = RecordStore::new(&remote.join("host")).durable_epoch()?;
        let instance = AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: gateway.id.clone(),
                key_fingerprint: record.coordinator_key,
                epoch,
            },
        };
        let registry = Arc::new(Registry::open(remote)?);
        let grants = Arc::new(PersonalUiaGrantStore::from_directory(
            open_private(&state.join("grants"))?,
            instance.clone(),
            registry.clone(),
        )?);
        let member = registry.owner_provisioning_membership(&phone_device)?;
        let other_member = registry.owner_provisioning_membership(&other_device)?;
        let expires_at = Timestamp::now().checked_add(SignedDuration::from_secs(600))?;
        let capabilities = [
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ];
        let send_revision = grants.grant(&member, None, expires_at, &capabilities)?;
        grants.grant(&other_member, None, expires_at, &capabilities)?;
        let send = PersonalUiaGrantState {
            node: member.node.clone(),
            key_fingerprint: member.key_fingerprint,
            membership_revision: member.issued_revision,
            revision: send_revision,
            expires_at,
            capabilities: capabilities.to_vec(),
            revoked: false,
        };
        let route = record
            .model_route
            .as_ref()
            .ok_or("missing fixture model route")?;
        let processor = processor_route_for_config(
            &resolved,
            &route.provider,
            &route.model,
            record.config_revision,
        )?;
        let grant = publish_fixture(
            &state,
            &record,
            &member,
            &send,
            FACT,
            APPROVED_BODY,
            &processor,
        )?;

        assert_tcp_rejects_personal_uia(&ingress, &gateway, &phone).await?;
        assert_no_provider_request(&mut model.requests);

        let mut spec = crate::runtime_entry::runtime_spec(
            EntryKind::OneShot,
            &home,
            &profile,
            Principal::trusted_ingress(
                PrincipalKind::Operation,
                "personal-uia-test-coordinator",
                IngressSurface::Gateway,
                PermissionTier::Observer,
            ),
        );
        spec.embedded = None;
        let mut composer = build_personal_uia_composer(
            &instance,
            &record,
            spec.clone(),
            ModelSource::Configured,
            None,
        )?;
        let transcript = InMemoryStateStore::new();
        let head = Cursor::start(1);
        let purpose = PersonalTurnPurpose::Converse;
        let message = || PersonalTurnMessage {
            id: ItemId::new(),
            text: RECALL.to_owned(),
        };
        let input_with_deadline = |sender, commit_expires_at| -> TestResult<PersonalRecallInput> {
            Ok(PersonalRecallInput {
                fact_name: FACT.to_owned(),
                store: open_fact_store(&state, &grant)?,
                authority: Arc::new(LocalDisclosure {
                    directory: RecallDirectory::new(state.clone(), Arc::new(open_private(&state)?)),
                    grants: Arc::clone(&grants),
                    instance: instance.clone(),
                    record: record.clone(),
                    approved: grant.clone(),
                    commit_expires_at,
                    sender,
                }),
            })
        };
        let input = |sender| input_with_deadline(sender, grant.expires_at);

        if matches!(revoke_at, RevokeAt::BetweenHistoryParts) {
            history_parts::arm(&model.reply_gate)?;
        }
        assert!(matches!(
            composer
                .compose(
                    &LocalLease(&transcript, &record.canonical_session),
                    head,
                    purpose,
                    PersonalTurnMessage {
                        id: ItemId::new(),
                        text: "Hello without recall.".to_owned()
                    },
                    CancelToken::new(),
                )
                .await?,
            TurnOutcome::Completed,
        ));
        let ordinary = next_request(&mut model.requests).await?;
        assert!(!ordinary.to_string().contains(APPROVED_BODY));
        if matches!(revoke_at, RevokeAt::BetweenHistoryParts) {
            let history = transcript.load_history(&record.canonical_session).await?;
            history_parts::check_wire(
                history.items(),
                &grants,
                &instance,
                &member,
                &send,
                record.config_revision,
            )?;
            assert_no_provider_request(&mut model.requests);
            return Ok(());
        }

        let expected_head = Cursor { durable: 2, ..head };
        let unrelated = message();
        assert!(
            composer
                .prepare_recall(expected_head, purpose, &unrelated, input(other_member)?)
                .await
                .is_err()
        );
        assert_no_provider_request(&mut model.requests);

        let echo = if matches!(revoke_at, RevokeAt::AfterEcho) {
            Some(history_reuse::Echo::arm(&model, input(member.clone())?)?)
        } else {
            None
        };
        let allowed = message();
        let prepared = composer
            .prepare_recall(expected_head, purpose, &allowed, input(member.clone())?)
            .await?;
        assert!(matches!(
            composer
                .compose_with_recall(
                    &LocalLease(&transcript, &record.canonical_session),
                    expected_head,
                    purpose,
                    allowed,
                    CancelToken::new(),
                    prepared,
                )
                .await?,
            TurnOutcome::Completed,
        ));
        let request = next_request(&mut model.requests).await?;
        assert_eq!(request["model"], MODEL);
        assert!(request["messages"].to_string().contains(APPROVED_BODY));

        let expected_head = Cursor { durable: 4, ..head };
        if let Some(mut echo) = echo {
            echo.assert_read()?;
            let _owner = persona::owner_socket(&home, &gateway)?;
            history_reuse::revoke(&home, &phone_device, &instance).await?;
            assert!(grants.current_grant(&instance, &member)?.is_some_and(|grant| {
                grant.revision == send_revision
                    && grant.expires_at == expires_at
                    && grant.capabilities.as_slice() == capabilities.as_slice()
            }));
            // Start with an empty in-process session on the same approved route.
            drop(composer);
            let mut resumed = build_personal_uia_composer(
                &instance,
                &record,
                spec.clone(),
                ModelSource::Configured,
                None,
            )?;
            assert!(resumed.recall_processor_route() == Some(processor.as_str()));
            let check = echo.check(&mut resumed, &transcript, &mut model, expected_head);
            return Box::pin(check).await;
        }
        if let RevokeAt::CombinedReply(expiry) = revoke_at {
            let (fact_until, persona_until) = match expiry {
                Expiry::Neither => (grant.expires_at, grant.expires_at),
                Expiry::Persona => (grant.expires_at, Timestamp::MIN),
                Expiry::Recall => (Timestamp::MIN, grant.expires_at),
            };
            let combined = PersonalTurnMessage {
                id: ItemId::new(),
                text: format!("/recall+persona {FACT} Which fact is approved?"),
            };
            let id = combined.id.clone();
            let recall = composer
                .prepare_recall(
                    expected_head,
                    purpose,
                    &combined,
                    input_with_deadline(member.clone(), fact_until)?,
                )
                .await?;
            let approval = LocalPersonaDisclosure {
                digest: composer.persona_projection_digest()?,
                route: processor.clone(),
                commit_expires_at: persona_until,
            };
            let persona = composer
                .prepare_persona(expected_head, purpose, &combined, Arc::new(approval))
                .await?;
            let outcome = composer
                .compose_with_persona(
                    &LocalLease(&transcript, &record.canonical_session),
                    expected_head,
                    purpose,
                    combined,
                    CancelToken::new(),
                    PersonalContextDisclosure {
                        persona,
                        recall: Some(recall),
                    },
                )
                .await;
            let payload = next_request(&mut model.requests).await?;
            persona::assert_original_projection(&payload)?;
            let messages = payload["messages"].as_array().ok_or("missing messages")?;
            assert!(messages.iter().any(|message| {
                let content = message["content"].to_string();
                message["role"] == "user"
                    && content.contains("personal.recall")
                    && content.contains("trust=Data")
                    && content.contains(APPROVED_BODY)
            }));
            assert_no_provider_request(&mut model.requests);
            let history = transcript.load_history(&record.canonical_session).await?;
            if matches!(expiry, Expiry::Neither) {
                assert!(matches!(outcome?, TurnOutcome::Completed));
                assert_eq!(history.len(), 6);
                assert!(matches!(history.last(), Some(TurnItem::AssistantMessage(_))));
            } else {
                assert!(matches!(
                    outcome,
                    Err(harw_core::CoreError::SessionStore(
                        harw_session_store::SessionStoreError::Io(error)
                    )) if error.kind() == std::io::ErrorKind::PermissionDenied
                ));
                assert_eq!(history.len(), 5);
                assert!(matches!(history.last(), Some(TurnItem::UserMessage(user)) if user.id == id));
            }
            return Ok(());
        }
        if matches!(revoke_at, RevokeAt::Dispatch) {
            let queued = message();
            let queued_id = queued.id.clone();
            let prepared = composer
                .prepare_recall(expected_head, purpose, &queued, input(member.clone())?)
                .await?;
            let withdrawal = Arc::clone(&grants);
            let (send, received) = std::sync::mpsc::channel();
            // The outer check runs on the HTTP worker after request construction,
            // just before the composer's own checks. Always allow dispatch here.
            let outcome = harw_provider_http::ExactRequestAdmission::with_scope(
                move || {
                    let _ = send.send(withdrawal.revoke(&phone_device, send_revision));
                    true
                },
                composer.compose_with_recall(
                    &LocalLease(&transcript, &record.canonical_session),
                    expected_head,
                    purpose,
                    queued,
                    CancelToken::new(),
                    prepared,
                ),
            )
            .await;
            let revoked_revision = received.try_recv()??;
            assert!(revoked_revision > send_revision);
            assert!(received.try_recv().is_err());
            assert!(grants.current_grant(&instance, &member)?.is_none());
            let Err(error) = outcome else {
                return Err("revoked recall unexpectedly returned an outcome".into());
            };
            assert!(!error.to_string().contains(APPROVED_BODY));
            assert!(matches!(
                error,
                harw_core::CoreError::Model(harw_core::ModelError::Auth { .. })
            ));
            assert_no_provider_request(&mut model.requests);

            let history = transcript.load_history(&record.canonical_session).await?;
            let tail = history
                .items()
                .get(usize::try_from(expected_head.durable)?..)
                .ok_or("missing history before the queued recall")?;
            assert!(matches!(
                tail.first(),
                Some(TurnItem::UserMessage(user)) if user.id == queued_id
            ));
            assert!(!tail.iter().any(|row| matches!(row, TurnItem::AssistantMessage(_))));
            assert!(!serde_json::to_string(tail)?.contains(APPROVED_BODY));
            return Ok(());
        }

        // The synthetic reply does not repeat the disclosed bytes. An ordinary
        // follow-up must not inherit the previous turn's private fragment.
        assert!(matches!(
            composer
                .compose(
                    &LocalLease(&transcript, &record.canonical_session),
                    expected_head,
                    purpose,
                    PersonalTurnMessage {
                        id: ItemId::new(),
                        text: "Continue without loading a fact.".to_owned(),
                    },
                    CancelToken::new(),
                )
                .await?,
            TurnOutcome::Completed,
        ));
        let follow_up = next_request(&mut model.requests).await?;
        assert!(!follow_up.to_string().contains(APPROVED_BODY));

        let expected_head = Cursor { durable: 6, ..head };
        let replay = message();
        let prepared = composer
            .prepare_recall(expected_head, purpose, &replay, input(member.clone())?)
            .await?;
        // Keep the sender, message, transcript, store and processor identical.
        // Only the composer epoch changes. The old proof cannot cross it.
        let mut successor = instance.clone();
        successor.coordinator.epoch = epoch.checked_add(1).ok_or("fixture epoch exhausted")?;
        let mut successor_composer =
            build_personal_uia_composer(&successor, &record, spec, ModelSource::Configured, None)?;
        assert!(
            successor_composer
                .compose_with_recall(
                    &LocalLease(&transcript, &record.canonical_session),
                    expected_head,
                    purpose,
                    replay,
                    CancelToken::new(),
                    prepared,
                )
                .await
                .is_err()
        );
        assert_no_provider_request(&mut model.requests);

        // This composer rejected the stale fact before writing. Its first
        // message now has only Persona consent, valid at dispatch and return.
        let persona_store = InMemoryStateStore::new();
        let persona_message = PersonalTurnMessage {
            id: ItemId::new(),
            text: persona::PERSONA_REQUEST.to_owned(),
        };
        let persona_id = persona_message.id.clone();
        let approval = LocalPersonaDisclosure {
            digest: successor_composer.persona_projection_digest()?,
            route: processor.clone(),
            commit_expires_at: Timestamp::MIN,
        };
        let prepared = successor_composer
            .prepare_persona(head, purpose, &persona_message, Arc::new(approval))
            .await?;
        let result = successor_composer
            .compose_with_persona(
                &LocalLease(&persona_store, &record.canonical_session),
                head,
                purpose,
                persona_message,
                CancelToken::new(),
                PersonalContextDisclosure {
                    persona: prepared,
                    recall: None,
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(harw_core::CoreError::SessionStore(harw_session_store::SessionStoreError::Io(error)))
                if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
        let sent = next_request(&mut model.requests).await?;
        assert!(sent["messages"].to_string().contains(persona::PERSONA_NAME));
        assert!(!sent["messages"].to_string().contains(APPROVED_BODY));
        let history = persona_store.load_history(&record.canonical_session).await?;
        assert_eq!(history.len(), 1);
        assert!(
            matches!(history.last(), Some(TurnItem::UserMessage(user)) if user.id == persona_id)
        );

        // The sender, fact and processor stay approved through the model
        // response. Only the independent reply deadline has elapsed.
        let expired = message();
        let expired_id = expired.id.clone();
        let prepared = composer
            .prepare_recall(
                expected_head,
                purpose,
                &expired,
                input_with_deadline(member.clone(), Timestamp::MIN)?,
            )
            .await?;
        let result = composer
            .compose_with_recall(
                &LocalLease(&transcript, &record.canonical_session),
                expected_head,
                purpose,
                expired,
                CancelToken::new(),
                prepared,
            )
            .await;
        assert!(matches!(
            result,
            Err(harw_core::CoreError::SessionStore(harw_session_store::SessionStoreError::Io(error)))
                if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
        let sent = next_request(&mut model.requests).await?;
        assert!(sent["messages"].to_string().contains(APPROVED_BODY));
        let history = transcript.load_history(&record.canonical_session).await?;
        assert_eq!(history.len(), 7);
        assert!(matches!(history.last(), Some(TurnItem::UserMessage(user)) if user.id == expired_id));

        let expected_head = Cursor { durable: 7, ..head };
        let stale = message();
        let prepared = composer
            .prepare_recall(expected_head, purpose, &stale, input(member)?)
            .await?;
        grants.revoke(&phone_device, send_revision)?;
        let outcome = composer
            .compose_with_recall(
                &LocalLease(&transcript, &record.canonical_session),
                expected_head,
                purpose,
                stale,
                CancelToken::new(),
                prepared,
            )
            .await;
        assert!(!matches!(outcome, Ok(TurnOutcome::Completed)));
        assert_no_provider_request(&mut model.requests);
        Ok(())
    }
    .await;
    ingress.shutdown().await;
    exercise
}

async fn assert_tcp_rejects_personal_uia(
    ingress: &RemoteIngress,
    gateway: &TestNode,
    phone: &TestNode,
) -> TestResult {
    let verifier = TranscriptWrappedVerifier::new(pinned(&gateway.identity)?);
    let connection = NodeTransportClient::connect(
        ingress.addr().ok_or("no loopback TCP listener")?,
        &phone.local,
        &gateway.id,
        &verifier,
    )
    .await?;
    let (path, protocol) = ClientChannel::Assistant
        .session_wire_route()
        .ok_or("no Assistant route")?;
    let (request, _) = harw_session_ws::upgrade::client_request_for("localhost", path, protocol)?;
    assert!(matches!(
        connection.upgrade(request.map(|_| empty_body())).await,
        Err(UpgradeError::NotSwitched(404)),
    ));
    Ok(())
}

fn assert_no_provider_request(requests: &mut mpsc::Receiver<Value>) {
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

struct LocalPersonaDisclosure {
    digest: ContentDigest,
    route: String,
    commit_expires_at: Timestamp,
}

impl PersonalPersonaDisclosureAuthority for LocalPersonaDisclosure {
    fn current_disclosure(
        &self,
        check: &PersonalPersonaCheck<'_>,
    ) -> Option<PersonalPersonaApproval> {
        (check.projection_digest == self.digest && check.processor_route == self.route).then(|| {
            PersonalPersonaApproval {
                allow_canonical_readership: true,
                revalidate: Arc::new(|| true),
            }
        })
    }

    fn commit_gate(
        &self,
        check: &PersonalPersonaCheck<'_>,
    ) -> Option<(PersonalRecallCommitGate, Timestamp)> {
        self.current_disclosure(check)?;
        let gate: PersonalRecallCommitGate = Arc::new(|append| append());
        Some((gate, self.commit_expires_at))
    }
}

#[derive(Clone)]
struct LocalDisclosure {
    directory: RecallDirectory,
    grants: Arc<PersonalUiaGrantStore>,
    instance: AssistantInstanceRef,
    record: PersonalUiaRecord,
    approved: MemoryRecord,
    commit_expires_at: Timestamp,
    sender: VerifiedUserMembership,
}

impl LocalDisclosure {
    fn is_current(&self, route: &str) -> bool {
        self.directory
            .with_current_disclosure(&self.sender.device, FACT, |policy| {
                let grant = self
                    .grants
                    .current_grant(&self.instance, &self.sender)?
                    .ok_or(HostError::Revoked)?;
                if policy != &self.approved
                    || !grant
                        .capabilities
                        .contains(&AssistantCapability::ReadConversation)
                    || !grant
                        .capabilities
                        .contains(&AssistantCapability::SendMessage)
                    || !policy.permits(
                        &self.record,
                        &self.sender,
                        grant.revision,
                        grant.expires_at,
                        route,
                        Timestamp::now(),
                    )
                {
                    return Err(HostError::Revoked);
                }
                Ok(())
            })
            .is_ok()
    }
}

impl PersonalRecallAuthority for LocalDisclosure {
    fn current_access<'a>(&self, check: &PersonalRecallCheck<'a>) -> Option<CurrentFactAccess<'a>> {
        let ProcessorDestination::RemoteInference(processor) = check.route.destination else {
            return None;
        };
        if check.name != FACT
            || check.turn.binding.instance != self.instance
            || !self.is_current(check.route.route)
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
        fact_digest: ContentDigest,
    ) -> Option<PersonalRecallSendCheck> {
        if fact_digest != self.approved.fact_digest {
            return None;
        }
        let authority = self.clone();
        let route = check.route.route.to_owned();
        Some(Arc::new(move || authority.is_current(&route)))
    }

    fn commit_gate(
        &self,
        check: &PersonalRecallCheck<'_>,
        digest: ContentDigest,
    ) -> Option<(PersonalRecallCommitGate, Timestamp)> {
        let current = self.provider_pre_send(check, digest)?;
        let gate: PersonalRecallCommitGate = Arc::new(move |append| {
            if !current() {
                return Err(
                    harw_session_store::SessionStoreError::Io(std::io::Error::other(
                        "fixture recall grant withdrawn",
                    ))
                    .into(),
                );
            }
            append()
        });
        Some((gate, self.commit_expires_at))
    }
}

struct LocalLease<'a>(&'a InMemoryStateStore, &'a SessionId);

impl PersonalTurnAuthority for LocalLease<'_> {
    fn acquire<'a>(
        &'a self,
        check: PersonalTurnCheck<'a>,
    ) -> PersonalTurnFuture<'a, Box<dyn PersonalTurnLease + 'a>> {
        Box::pin(async move {
            if &check.binding.canonical_session != self.1 {
                return Err(RuntimeError::Trust {
                    detail: "unexpected fixture session".into(),
                });
            }
            let lease: Box<dyn PersonalTurnLease + 'a> = Box::new(LocalLease(self.0, self.1));
            Ok(lease)
        })
    }
}

impl PersonalTurnLease for LocalLease<'_> {
    fn revalidate(&self) -> PersonalTurnFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn provider_pre_send(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
        Some(Arc::new(|| true))
    }

    fn load_history(&self) -> ExtFuture<'_, StateStoreResult<ConversationHistory>> {
        self.0.load_history(self.1)
    }

    fn append_turn<'a>(&'a self, item: &'a TurnItem) -> ExtFuture<'a, StateStoreResult<()>> {
        self.0.save_turn(self.1, item)
    }

    fn append_disclosed_reply<'a>(
        &'a self,
        item: &'a TurnItem,
        gate: PersonalRecallCommitGate,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            use std::task::{Context, Poll, Waker};

            gate(&mut || {
                // The testing store's append uses only a synchronous mutex.
                // Never suspend or perform asynchronous I/O inside this gate.
                match self
                    .0
                    .save_turn(self.1, item)
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                {
                    Poll::Ready(result) => result,
                    Poll::Pending => Err(harw_session_store::SessionStoreError::Io(
                        std::io::Error::other("fixture append unexpectedly suspended"),
                    )
                    .into()),
                }
            })
        })
    }
}
