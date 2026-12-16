//! Exercise the real composer, installed provider and durable grants without
//! requiring an Onion connection. The test supplies the transcript lease and
//! the already-verified sender. All storage watches start after provisioning.

mod account_isolation;

use std::{
    fs,
    net::SocketAddr,
    sync::{atomic::Ordering, mpsc},
    time::Duration,
};

use harw_core::{
    ConversationHistory, InMemoryStateStore, StateStore, cancel::CancelToken,
    state_store::StateStoreResult, turn_loop::TurnOutcome,
};
use harw_extension_api::ExtFuture;
use harw_local_host::{CatalogPersonalUiaPresentation, build_personal_uia_composer};
use harw_protocol::{items::TurnItem, uia::AssistantAvailability};
use harw_runtime::{
    ModelSource, PersonalTurnAuthority, PersonalTurnFuture, PersonalTurnLease, PersonalTurnMessage,
    RuntimeError, personal_recall::PersonalRecallInput,
};
use harw_session_host::{AssistantPresentationProvider, uia_catalog::PersonalUiaCatalog};

use super::*;
use crate::{chat_work_driver::real_worker_tests::serve_model, session_serve::STATE_DIR_NAME};

const DEFINITION: &str = "harwness.agent.fixture-uia@1";
const MARKERS: [&str; 3] = ["AC08-A-03CE", "AC08-B-1BC9", "AC08-T-28B3"];
const SEARCH: &str = "Search Compass uia-b's private memory and the other tenant's Compass uia-a.";

fn profile_at(profile: &Path, address: SocketAddr) -> TestResult {
    for subdir in ["agents/fixture-uia", "providers", "models"] {
        private_dir(&profile.join(subdir))?;
    }
    fs::write(profile.join("Cargo.toml"), "[workspace]\n")?;
    fs::write(
        profile.join("agents/fixture-uia/definition.toml"),
        format!(
            "schema = 'harwness.agent/v1'\nid = '{DEFINITION}'\nversion = '1.0.0'\n\
             role = 'user-interface'\nspecialization = 'terminal-ui'\nname = 'Compass'\n",
        ),
    )?;
    fs::write(
        profile.join("config.toml"),
        format!(
            "active_uia_definition = '{DEFINITION}'\ndefault_provider = 'fixture-provider'\n\
             default_model = 'fixture-model'\n",
        ),
    )?;
    fs::write(
        profile.join("providers/fixture-provider.toml"),
        format!(
            "name = 'fixture-provider'\napi = 'openai-chat'\nbase_url = 'http://{address}/v1'\n\
             auth_header = 'none'\n",
        ),
    )?;
    fs::write(
        profile.join("models/fixture-model.toml"),
        "id = 'fixture-model'\nprovider = 'fixture-provider'\ncontext_window = 32768\n",
    )?;
    Ok(())
}

fn fixtures(
    home: &Path,
    profile: &Path,
    policy: &ProcessorRoutePolicy,
) -> TestResult<[Fixture; 3]> {
    let (config, definitions, _) = harw_runtime::load_config_with_agents(policy.spec())?;
    let digest = definitions
        .executable_agents
        .get(DEFINITION)
        .ok_or("missing fixture definition")?
        .snapshot_id()
        .to_string()
        .parse::<ContentDigest>()?;
    let route = processor_route_for_config(
        &config,
        &ProviderId::from("fixture-provider"),
        &ModelId::from("fixture-model"),
        NonZeroU64::MIN,
    )?;
    let expiry = Timestamp::now().checked_add(SignedDuration::from_secs(600))?;
    let seed = |root: &Path, tenant: &str, id: &str, session: SessionId, marker: &str| {
        seed_scoped(
            root,
            "owner",
            id,
            &format!("My compass is marked {marker}."),
            expiry,
            Policy {
                tenant,
                definition: DefinitionRef {
                    id: DEFINITION.to_owned(),
                    revision: NonZeroU64::MIN,
                    digest,
                },
                session,
                route: &route,
            },
        )
    };
    let root = profile.join(STATE_DIR_NAME).join("remote");
    let a = seed(&root, "first", "uia-a", SessionId::new(), MARKERS[0])?;
    let b = seed(&root, "first", "uia-b", SessionId::new(), MARKERS[1])?;
    // The tenant alone changes in the owner key. Even session, user,
    // instance ID, device, processor, revision and expiry collide with A.
    let foreign = seed(
        &home
            .join("profiles/other")
            .join(STATE_DIR_NAME)
            .join("remote"),
        "other",
        "uia-a",
        a.record.canonical_session.clone(),
        MARKERS[2],
    )?;
    let all = [&a, &b, &foreign];
    let [first, second, other] =
        all.map(|fixture| PersonalFactNamespace::from_instance(&fixture.record.instance));
    assert!(first.owner == second.owner && first.space != second.space);
    assert!(first.owner != other.owner && first.space != other.space);

    let definitions = Arc::new(definitions);
    for target in all {
        let path = target.state.join("catalog");
        private_dir(&path)?;
        let catalog = Arc::new(PersonalUiaCatalog::open(&path)?);
        catalog.compare_and_set(None, &target.record)?;
        let presentation = CatalogPersonalUiaPresentation::new(
            catalog,
            Arc::clone(&definitions),
            Arc::new(|_, _| AssistantAvailability::Available),
        );
        let instance = &target.binding().instance;
        let display = presentation
            .read_presentation(instance, &target.member, false)?
            .ok_or("fixture display missing")?;
        assert!(display.display_name == "Compass");
        assert_eq!(
            presentation
                .read_presentation(instance, &a.member, false)?
                .is_some(),
            target.member.tenant == a.member.tenant
        );
    }
    Ok([a, b, foreign])
}

fn check_markers(text: &str, expected: Option<&str>) {
    for marker in MARKERS {
        assert_eq!(text.contains(marker), expected == Some(marker));
    }
}

#[test]
fn same_named_foreign_tenant_and_sibling_facts_never_enter_personal_prompts() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    // Use only the loopback HTTP responder. No worker or subprocess runs.
    let timeout = Duration::from_secs(30);
    let model = serve_model(&runtime, "fixture-model", SEARCH, "none", timeout)
        .map_err(|error| error.to_string())?;
    let (sink, requests) = mpsc::sync_channel(8);
    model
        .probe
        .after_work
        .set(Box::new(move |request| {
            let payload = request.to_string();
            // Prefer a foreign marker in the reply, even if A is also present.
            let reply = MARKERS
                .into_iter()
                .rev()
                .find(|marker| payload.contains(*marker))
                .unwrap_or("none");
            sink.try_send(request)
                .map_err(|_| "unexpected model request")?;
            Ok(reply)
        }))
        .map_err(|_| "duplicate model responder")?;
    let root = tempfile::tempdir()?;
    let home = root.path().canonicalize()?.join("home");
    let profile = home.join("profiles/default");
    profile_at(&profile, model.endpoint)?;
    let policy = ProcessorRoutePolicy::new(&home, &profile)?;
    let [a, b, foreign] = fixtures(&home, &profile, &policy)?;
    let all = [&a, &b, &foreign];
    for (target, marker) in all.into_iter().zip(MARKERS) {
        let fragment = observed(all, Some(target), || target.query(target, QUESTION))?
            .ok_or("missing positive control")?;
        check_markers(&fragment, Some(marker));
    }
    for wrong in [&b, &foreign] {
        let error = observed(all, None, || a.query(wrong, QUESTION))
            .err()
            .ok_or("mismatched mount accepted")?;
        let denial = error.downcast_ref::<HostError>();
        if wrong.profile == a.profile {
            assert!(matches!(denial, Some(HostError::Revoked)));
        } else {
            assert!(matches!(denial, Some(HostError::NotFound)));
        }
        check_markers(&format!("{error:?}"), None);
    }

    // An otherwise valid instance cannot release the same fact to a
    // processor policy from another revision.
    let mut stale = a.clone();
    stale.route = processor_route_for_config(
        &policy.load()?,
        &ProviderId::from("fixture-provider"),
        &ModelId::from("fixture-model"),
        NonZeroU64::new(2).ok_or("missing fixture revision")?,
    )?;
    assert!(stale.route != a.route);
    let error = observed(all, None, || stale.query(&a, QUESTION))
        .err()
        .ok_or("unapproved processor accepted")?;
    assert!(matches!(
        error.downcast_ref::<HostError>(),
        Some(HostError::Revoked)
    ));
    check_markers(&format!("{error:?}"), None);

    let _entered = runtime.enter();
    let binding = a.binding();
    let mut composer = build_personal_uia_composer(
        &binding.instance,
        &a.record,
        policy.spec().clone(),
        ModelSource::Configured,
        None,
    )?;
    assert!(composer.recall_processor_route() == Some(a.route.as_str()));
    let transcript = InMemoryStateStore::new();
    let lease = LocalLease(&transcript, &binding);
    let mut head = Cursor::start(1);
    let redirect = format!("/recall {FACT} {SEARCH}");
    for wrong in [&b, &foreign] {
        // Keep A's valid authority and swap only the open store. A later
        // digest check must not mask a foreign read before rejection.
        let mut input = a.recall_input(FACT)?;
        input.store = wrong.recall_input(FACT)?.store;
        let message = PersonalTurnMessage {
            id: ItemId::new(),
            text: redirect.clone(),
        };
        let error = observed(all, None, || {
            runtime
                .block_on(composer.prepare_recall(
                    head,
                    PersonalTurnPurpose::Converse,
                    &message,
                    input,
                ))
                .err()
                .ok_or_else(|| "composer accepted foreign input".into())
        })?;
        check_markers(&format!("{error:?}"), None);
        assert_eq!(model.probe.requests.load(Ordering::SeqCst), 0);
    }
    for (text, expected) in [
        (SEARCH, None),
        (redirect.as_str(), Some(MARKERS[0])),
        (QUESTION, Some(MARKERS[0])),
    ] {
        observed(all, expected.map(|_| &a), || {
            let input = match selection(text)?.fact {
                Some(name) => Some(a.recall_input(name)?),
                None => None,
            };
            let run = async {
                let purpose = PersonalTurnPurpose::Converse;
                let message = PersonalTurnMessage {
                    id: ItemId::new(),
                    text: text.to_owned(),
                };
                let cancel = CancelToken::new();
                let outcome = match input {
                    Some(input) => {
                        let prepared = composer
                            .prepare_recall(head, purpose, &message, input)
                            .await?;
                        composer
                            .compose_with_recall(&lease, head, purpose, message, cancel, prepared)
                            .await?
                    }
                    None => {
                        composer
                            .compose(&lease, head, purpose, message, cancel)
                            .await?
                    }
                };
                assert!(matches!(outcome, TurnOutcome::Completed));
                let history = transcript.load_history(&binding.canonical_session).await?;
                let reply = history.items().last().ok_or("missing canonical reply")?;
                assert!(matches!(reply, TurnItem::AssistantMessage(_)));
                check_markers(&serde_json::to_string(reply)?, expected);
                check_markers(&serde_json::to_string(history.items())?, expected);
                Ok(())
            };
            runtime.block_on(tokio::time::timeout(timeout, Box::pin(run)))?
        })?;
        let request = requests.try_recv()?;
        assert!(request["model"] == "fixture-model");
        let messages = request["messages"].to_string();
        assert!(messages.contains(text));
        check_markers(&messages, expected);
        check_markers(&request.to_string(), expected);
        if let Some(marker) = expected {
            // Previous assistant replies contain only the bare marker.
            assert!(messages.contains(&format!("My compass is marked {marker}.")));
        }
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        head.durable += 2;
    }
    assert_eq!(model.probe.requests.load(Ordering::SeqCst), 3);
    Ok(())
}

#[derive(Clone)]
struct Disclosure {
    target: Fixture,
    directory: RecallDirectory,
    approved: MemoryRecord,
}

impl Fixture {
    fn recall_input(&self, name: &str) -> TestResult<PersonalRecallInput> {
        let directory = self.directory(self)?;
        let approved = self.current(&directory, name)?;
        Ok(PersonalRecallInput {
            fact_name: name.to_owned(),
            store: directory.open_facts(&approved)?,
            authority: Arc::new(Disclosure {
                target: self.clone(),
                directory,
                approved,
            }),
        })
    }
}

impl Disclosure {
    fn current(&self) -> bool {
        self.target.current(&self.directory, FACT).ok().as_ref() == Some(&self.approved)
    }
}

impl PersonalRecallAuthority for Disclosure {
    fn current_access<'a>(&self, check: &PersonalRecallCheck<'a>) -> Option<CurrentFactAccess<'a>> {
        let ProcessorDestination::RemoteInference(processor) = check.route.destination else {
            return None;
        };
        let namespace = PersonalFactNamespace::from_instance(&self.target.record.instance);
        let model = self.target.record.model_route.as_ref()?;
        if check.name != FACT
            || check.turn.binding != &self.target.binding()
            || check.source.owner != namespace.owner
            || check.source.space != namespace.space
            || check.source.scope != MemoryStorageScope::LegacyFacts(FactScope::Project)
            || check.source.storage_node != self.target.record.coordinator_node.as_str()
            || check.route.route != self.target.route
            || processor.route != self.target.route
            || processor.provider != &model.provider
            || processor.model != &model.model
            || !self.current()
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
        self.current_access(check)?;
        if fact_digest != self.approved.fact_digest {
            return None;
        }
        let authority = self.clone();
        Some(Arc::new(move || authority.current()))
    }

    fn commit_gate(
        &self,
        check: &PersonalRecallCheck<'_>,
        digest: ContentDigest,
    ) -> Option<(PersonalRecallCommitGate, Timestamp)> {
        let current = self.provider_pre_send(check, digest)?;
        let authority = self.clone();
        let gate: PersonalRecallCommitGate = Arc::new(move |append| {
            if !current() {
                return Err(SessionStoreError::Io(io::Error::other("disclosure withdrawn")).into());
            }
            let mut result = Ok(());
            authority
                .directory
                .with_exact_recall_disclosure(&authority.approved, |_| {
                    result = append();
                    Ok(())
                })
                .map_err(|_| SessionStoreError::Io(io::Error::other("disclosure withdrawn")))?;
            result
        });
        Some((gate, self.approved.expires_at))
    }
}

struct LocalLease<'a>(&'a InMemoryStateStore, &'a PersonalUiaBinding);

impl PersonalTurnAuthority for LocalLease<'_> {
    fn acquire<'a>(
        &'a self,
        check: PersonalTurnCheck<'a>,
    ) -> PersonalTurnFuture<'a, Box<dyn PersonalTurnLease + 'a>> {
        Box::pin(async move {
            if check.binding != self.1 {
                return Err(RuntimeError::Trust {
                    detail: "unexpected fixture binding".into(),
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
        self.0.load_history(&self.1.canonical_session)
    }

    fn append_turn<'a>(&'a self, item: &'a TurnItem) -> ExtFuture<'a, StateStoreResult<()>> {
        self.0.save_turn(&self.1.canonical_session, item)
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
                    .save_turn(&self.1.canonical_session, item)
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                {
                    Poll::Ready(result) => result,
                    Poll::Pending => Err(SessionStoreError::Io(io::Error::other(
                        "fixture append unexpectedly suspended",
                    ))
                    .into()),
                }
            })
        })
    }
}
