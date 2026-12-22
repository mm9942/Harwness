//! Foreground compose for an explicitly mounted personal UIA.

use std::num::NonZeroU64;
use std::sync::Arc;

use harw_context::SectionName;
use harw_core::cancel::CancelToken;
use harw_core::state_store::StateStoreResult;
use harw_core::turn_loop::{PersonalTurnPurpose, TurnControl, TurnInput, TurnOutcome, run_turn};
use harw_core::{
    AgentSession, ConversationHistory, CoreError, CoreResult, ModelError, ModelFuture,
    ModelProvider, ModelRequest, SessionActivation, StateStore, ToolProfile,
};
use harw_extension_api::{ExtFuture, ExtensionRegistryBuilder};
use harw_protocol::items::{ContentPart, TurnItem};
use harw_protocol::session_wire::Cursor;
use harw_protocol::uia::{AssistantInstanceRef, DefinitionRef};
use harw_provider_http::ExactRequestAdmission;
use harw_session_store::SessionStoreError;
use harw_types::{AgentRole, ContentDigest, ItemId, ModelId, ProviderId, SessionId};

use super::{RuntimeAssembly, context_budget_for_window, session_model_limits};
use crate::{RuntimeError, RuntimeResult};

mod interaction;
pub mod persona;
pub mod recall;
use persona::{
    DeclaredPersona, PersonalPersonaDisclosureAuthority, PersonalPersonaSendCheck,
    PreparedPersonalPersona,
};
use recall::{
    BoundPersonalRecall, PersonalRecallCommitGate, PersonalRecallSelection,
    PersonalRecallSendCheck, PreparedPersonalRecall, recall_commit_denied,
};

/// Exact identity metadata from the trusted coordinator's personal catalog.
/// The definition digest is the digest of the lowered executable snapshot.
/// This value describes the target. Admission is acquired separately.
#[derive(Clone, Eq, PartialEq)]
pub struct PersonalUiaBinding {
    pub instance: AssistantInstanceRef,
    pub canonical_session: SessionId,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
}

pub(super) struct PersonalAssemblySelection {
    pub binding: PersonalUiaBinding,
    pub provider: ProviderId,
    pub model: ModelId,
    pub exact_http_backend: bool,
}

/// One foreground message bound to its coordinator-derived transcript ID.
pub struct PersonalTurnMessage {
    pub id: ItemId,
    pub text: String,
}

/// The entire scope whose current authority the coordinator must validate.
#[derive(Clone, Copy)]
pub struct PersonalTurnCheck<'a> {
    pub binding: &'a PersonalUiaBinding,
    pub expected_head: Cursor,
    pub message_id: &'a ItemId,
    pub message_digest: ContentDigest,
    pub provider: &'a ProviderId,
    pub model: &'a ModelId,
    pub purpose: PersonalTurnPurpose,
}

pub type PersonalTurnFuture<'a, T> = ExtFuture<'a, RuntimeResult<T>>;

/// Coordinator authority for one caller's foreground message. Implementations
/// bind the live owner/device grant, canonical writer, expected transcript
/// head, configuration and approved disclosure route to the same turn.
pub trait PersonalTurnAuthority: Send + Sync {
    fn acquire<'a>(
        &'a self,
        check: PersonalTurnCheck<'a>,
    ) -> PersonalTurnFuture<'a, Box<dyn PersonalTurnLease + 'a>>;
}

/// An ordered coordinator admission held until the turn is durable. The
/// implementation must fence concurrent writer changes and revocation against
/// commits under this lease. A point-in-time grant lookup is insufficient.
pub trait PersonalTurnLease: Send + Sync {
    /// Revalidates disclosure to the exact model route before and after the
    /// provider call. Transcript operations have their own ordered fence.
    fn revalidate(&self) -> PersonalTurnFuture<'_, ()>;

    /// Capture the exact ordered authority for the provider's final dispatch
    /// check. The callback runs synchronously on the provider's blocking worker
    /// after queueing. An implementation without this authority refuses send.
    fn provider_pre_send(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
        None
    }

    /// Reads the canonical transcript at the head held by this lease.
    fn load_history(&self) -> ExtFuture<'_, StateStoreResult<ConversationHistory>>;

    /// Appends through the canonical writer while its admission, head and
    /// revocation checks remain ordered with the durable write. A returned
    /// success advances the lease's expected head. If durability is uncertain,
    /// the coordinator must reconcile under the same writer before any retry.
    fn append_turn<'a>(&'a self, item: &'a TurnItem) -> ExtFuture<'a, StateStoreResult<()>>;

    /// Append a disclosed reply inside the sender and all selected disclosure gates.
    fn append_disclosed_reply<'a>(
        &'a self,
        _item: &'a TurnItem,
        _gate: PersonalRecallCommitGate,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async { Err(recall_commit_denied()) })
    }

    /// Synchronous leases already check the deadline in the supplied gate.
    /// Durable leases must carry it through file preparation to the write.
    fn append_disclosed_reply_until<'a>(
        &'a self,
        item: &'a TurnItem,
        gate: PersonalRecallCommitGate,
        _expires_at: jiff::Timestamp,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.append_disclosed_reply(item, gate)
    }
}

/// Keep each held disclosure gate paired with its final write deadline.
type DisclosureCommit = (PersonalRecallCommitGate, jiff::Timestamp);

/// One private driver for the canonical personal transcript.
pub struct PersonalUiaComposer {
    session: AgentSession,
    provider: Arc<dyn ModelProvider>,
    provider_id: ProviderId,
    model_id: ModelId,
    direct_xai: bool,
    binding: PersonalUiaBinding,
    recall_route_id: Option<String>,
    persona: Option<Arc<DeclaredPersona>>,
}

/// Explicit context projections for one personal turn. A persona disclosure
/// can accompany a separately approved memory recall.
pub struct PersonalContextDisclosure {
    pub persona: PreparedPersonalPersona,
    pub recall: Option<PreparedPersonalRecall>,
}

impl RuntimeAssembly {
    /// Reserve this assembly's root slot for the exact configured personal UIA.
    ///
    /// This method is for a trusted coordinator using the canonical store and
    /// the authenticated catalog binding. It starts no turn and exposes no
    /// transport. Ordinary root construction has its own entrypoint.
    ///
    /// # Errors
    /// Rejects inconsistent bindings, an unspecified model route, or a root
    /// slot that has already been used.
    pub fn new_personal_composer(
        &self,
        binding: PersonalUiaBinding,
    ) -> RuntimeResult<PersonalUiaComposer> {
        self.check_embedded_transport()?;
        binding.instance.validate().map_err(|_| unbound())?;
        binding.definition.validate().map_err(|_| unbound())?;
        let selection = self.personal_selection.as_ref().ok_or_else(unbound)?;
        if selection.binding != binding
            || !self.root_is_uia()
            || self.root_session_id() != &binding.canonical_session
        {
            return Err(unbound());
        }
        let provider = selection.provider.as_str();
        let model = selection.model.as_str();

        let mut spawn = self.spawn_context.clone();
        let ceiling = spawn.ceiling.as_mut().ok_or_else(unbound)?;
        ceiling.sections = [
            SectionName::try_new("personal.role").map_err(|_| unbound())?,
            SectionName::try_new(TurnControl::PERSONAL_RECALL_SECTION).map_err(|_| unbound())?,
            SectionName::try_new(TurnControl::PERSONAL_PERSONA_SECTION).map_err(|_| unbound())?,
        ]
        .into();
        spawn.allowed_child_orchestrators.clear();
        spawn.approval_actor = None;
        spawn.trace = None;
        if self
            .model()
            .pinned_provider_id()
            .is_some_and(|id| id != provider)
            || self.model().pinned_model_id().is_some_and(|id| id != model)
        {
            return Err(RuntimeError::Provider {
                detail: "personal UIA provider and model must match the configured route"
                    .to_owned(),
            });
        }
        let limits = session_model_limits(
            &self.config,
            self.offline_echo,
            Some(model),
            None,
            Some(provider),
        );
        let provider_id = selection.provider.clone();
        let model_id = selection.model.clone();
        let direct_xai = selection.exact_http_backend
            && self.config.providers.get(provider).is_some_and(|route| {
                harw_provider_http::is_direct_xai(&route.api, &route.base_url)
            });
        let recall_route_id = if selection.exact_http_backend {
            Some(recall::processor_route_for_config(
                &self.config,
                &provider_id,
                &model_id,
                binding.config_revision,
            )?)
        } else {
            None
        };
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let mut session = AgentSession::new_with_id(
            binding.canonical_session.clone(),
            AgentRole::Assistant,
            None,
            ExtensionRegistryBuilder::default().build(),
            events,
        )
        .with_spawn_context(spawn)
        .with_reasoning_effort(self.spec.reasoning_effort)
        .with_activation(
            self.activation
                .intersect(&SessionActivation::new(ToolProfile::Minimal)),
        )
        .with_context_budget(context_budget_for_window(
            &self.config,
            limits.context_window,
        ))
        .with_configured_max_history_bytes(self.config.harness.compaction.max_history_bytes)
        .with_default_turn_limits(harw_core::turn_loop::TurnLimits {
            max_tool_calls: 0,
            ..self.turn_limits.to_core()
        });
        session.set_max_output_tokens(Some(limits.output_reserve_tokens()));
        // Check the existing Core ceiling/activation contract before taking the
        // single root slot. This starts no turn and consumes no host grant.
        TurnControl::new()
            .with_personal_purpose(&session, PersonalTurnPurpose::Converse)
            .map_err(|_| unbound())?;
        self.registry
            .lock()
            .map_err(|_| unbound())?
            .take()
            .ok_or_else(unbound)?;
        let persona = self
            .config_agents
            .executable_agents
            .get(&binding.definition.id)
            .filter(|definition| {
                definition
                    .snapshot_id()
                    .to_string()
                    .parse::<ContentDigest>()
                    .ok()
                    == Some(binding.definition.digest)
            })
            .and_then(DeclaredPersona::from_definition)
            .map(Arc::new);
        Ok(PersonalUiaComposer {
            session,
            provider: Arc::clone(self.model()),
            provider_id,
            model_id,
            direct_xai,
            binding,
            recall_route_id,
            persona,
        })
    }
}

impl PersonalUiaComposer {
    /// Returns the canonical binding used for this composer's admissions.
    #[must_use]
    pub const fn binding(&self) -> &PersonalUiaBinding {
        &self.binding
    }

    /// Opaque processing route to present to the separate memory authority.
    /// Overrides without a verified HTTP dispatch gate have no such route.
    #[must_use]
    pub fn recall_processor_route(&self) -> Option<&str> {
        self.recall_route_id.as_deref()
    }

    /// Prepare an owner-approved selection for this exact canonical message.
    /// Source and processor identity are resolved from this live composer.
    ///
    /// # Errors
    /// Rejects an unavailable or unapproved fact, processor or foreground turn.
    pub async fn prepare_recall(
        &mut self,
        expected_head: Cursor,
        purpose: PersonalTurnPurpose,
        message: &PersonalTurnMessage,
        input: impl Into<PersonalRecallSelection>,
    ) -> CoreResult<PreparedPersonalRecall> {
        if expected_head.live != 0 || message.text.trim().is_empty() {
            return Err(recall_unavailable());
        }
        let binding = BoundPersonalRecall {
            binding: self.binding.clone(),
            expected_head,
            message_id: message.id.clone(),
            message_digest: ContentDigest::of(message.text.as_bytes()),
            provider: self.provider_id.clone(),
            model: self.model_id.clone(),
            purpose,
            processor_route: self
                .recall_processor_route()
                .ok_or_else(recall_unavailable)?
                .to_owned(),
        };
        let selection = input.into();
        tokio::task::spawn_blocking(move || binding.prepare_selected(selection))
            .await
            .map_err(|_| recall_unavailable())?
            .map_err(|_| recall_unavailable())
    }

    /// Identify the bounded data that a trusted Owner approval would cover.
    /// This local computation confers no permission to send it.
    pub fn persona_projection_digest(&self) -> CoreResult<ContentDigest> {
        self.persona
            .as_ref()
            .ok_or_else(persona_unavailable)?
            .digest()
            .map_err(|_| persona_unavailable())
    }

    /// Prepare explicit Owner-approved persona data for one exact foreground
    /// request. Only the exact configured HTTP route can receive it.
    ///
    /// # Errors
    /// Rejects unavailable metadata, a noncanonical message, an unsupported
    /// provider or missing independent consent.
    pub async fn prepare_persona(
        &mut self,
        expected_head: Cursor,
        purpose: PersonalTurnPurpose,
        message: &PersonalTurnMessage,
        authority: Arc<dyn PersonalPersonaDisclosureAuthority>,
    ) -> CoreResult<PreparedPersonalPersona> {
        if expected_head.live != 0 || message.text.trim().is_empty() {
            return Err(persona_unavailable());
        }
        let persona = self.persona.clone().ok_or_else(persona_unavailable)?;
        let route = self
            .recall_processor_route()
            .ok_or_else(persona_unavailable)?
            .to_owned();
        let binding = self.binding.clone();
        let provider = self.provider_id.clone();
        let model = self.model_id.clone();
        let message_id = message.id.clone();
        let message_digest = ContentDigest::of(message.text.as_bytes());
        tokio::task::spawn_blocking(move || {
            let turn = PersonalTurnCheck {
                binding: &binding,
                expected_head,
                message_id: &message_id,
                message_digest,
                provider: &provider,
                model: &model,
                purpose,
            };
            if let Some(fields) = authority.owner_overrides() {
                persona
                    .with_owner_overrides(fields)?
                    .prepare(turn, &route, authority.as_ref())
            } else {
                persona.prepare(turn, &route, authority.as_ref())
            }
        })
        .await
        .map_err(|_| persona_unavailable())?
        .map_err(|_| persona_unavailable())
    }

    /// Compose one authorized foreground reply in the canonical transcript.
    ///
    /// The trusted coordinator supplies the authority for the authenticated
    /// caller on this request and independently admits delivery and transcript
    /// reads. This driver sends no live provider deltas.
    /// # Errors
    /// Rejects a missing or stale grant, a changed session, or a failed turn.
    pub async fn compose(
        &mut self,
        authority: &dyn PersonalTurnAuthority,
        expected_head: Cursor,
        purpose: PersonalTurnPurpose,
        message: PersonalTurnMessage,
        cancel: CancelToken,
    ) -> CoreResult<TurnOutcome> {
        self.compose_inner(
            authority,
            expected_head,
            purpose,
            message,
            cancel,
            (None, None),
        )
        .await
    }

    /// Compose using one explicitly admitted fact. The prepared recall must
    /// match this exact message, transcript head and HTTP processor route.
    /// Its own currentness check also gates the final model send.
    ///
    /// # Errors
    /// Rejects different or stale recall authority, unsupported providers,
    /// and any ordinary personal-turn admission or execution failure.
    pub async fn compose_with_recall(
        &mut self,
        authority: &dyn PersonalTurnAuthority,
        expected_head: Cursor,
        purpose: PersonalTurnPurpose,
        message: PersonalTurnMessage,
        cancel: CancelToken,
        recall: PreparedPersonalRecall,
    ) -> CoreResult<TurnOutcome> {
        self.compose_inner(
            authority,
            expected_head,
            purpose,
            message,
            cancel,
            (Some(recall), None),
        )
        .await
    }

    /// Compose with explicit independently authorized persona data. The
    /// normal compose entries never disclose persona metadata.
    ///
    /// # Errors
    /// Rejects a mismatched or withdrawn consent and any normal turn error.
    pub async fn compose_with_persona(
        &mut self,
        authority: &dyn PersonalTurnAuthority,
        expected_head: Cursor,
        purpose: PersonalTurnPurpose,
        message: PersonalTurnMessage,
        cancel: CancelToken,
        disclosure: PersonalContextDisclosure,
    ) -> CoreResult<TurnOutcome> {
        self.compose_inner(
            authority,
            expected_head,
            purpose,
            message,
            cancel,
            (disclosure.recall, Some(disclosure.persona)),
        )
        .await
    }

    async fn compose_inner(
        &mut self,
        authority: &dyn PersonalTurnAuthority,
        expected_head: Cursor,
        purpose: PersonalTurnPurpose,
        message: PersonalTurnMessage,
        cancel: CancelToken,
        (recall, persona): (
            Option<PreparedPersonalRecall>,
            Option<PreparedPersonalPersona>,
        ),
    ) -> CoreResult<TurnOutcome> {
        if expected_head.live != 0 || message.text.trim().is_empty() {
            return Err(CoreError::TurnRejected(
                "personal compose requires a foreground message and durable transcript head"
                    .to_owned(),
            ));
        }
        let mut control = TurnControl::new()
            .with_cancel(cancel)
            .with_personal_message(&self.session, purpose, message.id.clone())?;
        let message_digest = ContentDigest::of(message.text.as_bytes());
        let check = PersonalTurnCheck {
            binding: &self.binding,
            expected_head,
            message_id: &message.id,
            message_digest,
            provider: &self.provider_id,
            model: &self.model_id,
            purpose,
        };
        let (recall_provider_check, recall_commit_gate) = if let Some(recall) = recall {
            let processor = self
                .recall_processor_route()
                .ok_or_else(recall_unavailable)?;
            let (fragment, recall_check, commit_gate) = recall
                .for_turn(&check, processor)
                .map_err(|_| recall_unavailable())?;
            control = control.with_personal_recall(fragment)?;
            (Some(recall_check), Some(commit_gate))
        } else {
            (None, None)
        };
        let (persona_provider_check, disclosure_commit_gate) = if let Some(persona) = persona {
            let processor = self
                .recall_processor_route()
                .ok_or_else(persona_unavailable)?;
            let (fragment, current, commit) = persona
                .for_turn(&check, processor, recall_commit_gate)
                .map_err(|_| persona_unavailable())?;
            let before = Arc::clone(&current);
            if !tokio::task::spawn_blocking(move || before())
                .await
                .unwrap_or(false)
            {
                return Err(persona_unavailable());
            }
            control = control.with_personal_persona(fragment)?;
            (Some(current), Some(commit))
        } else {
            (None, recall_commit_gate)
        };
        let lease = authority.acquire(check).await.map_err(|_| unavailable())?;
        lease.revalidate().await.map_err(|_| unavailable())?;
        let state = AdmittedState {
            session: &self.binding.canonical_session,
            message_id: &message.id,
            message_digest,
            lease: lease.as_ref(),
            disclosure_commit_gate,
        };
        let model = AdmittedModel {
            inner: self.provider.as_ref(),
            lease: lease.as_ref(),
            provider: &self.provider_id,
            model: &self.model_id,
            direct_xai: self.direct_xai,
            recall_provider_check,
            persona_provider_check,
        };
        run_turn(
            &mut self.session,
            &model,
            &state,
            TurnInput::user(message.text).with_control(control),
        )
        .await
    }
}

struct AdmittedState<'a> {
    session: &'a SessionId,
    message_id: &'a ItemId,
    message_digest: ContentDigest,
    lease: &'a dyn PersonalTurnLease,
    disclosure_commit_gate: Option<DisclosureCommit>,
}

impl StateStore for AdmittedState<'_> {
    fn save_turn<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            self.check_session(sid)?;
            let admitted = match item {
                TurnItem::UserMessage(user) => {
                    &user.id == self.message_id
                        && user.files.is_empty()
                        && user.file_context.is_empty()
                        && matches!(user.content.as_slice(), [ContentPart::Text { text }]
                            if ContentDigest::of(text.as_bytes()) == self.message_digest)
                }
                TurnItem::AssistantMessage(_) | TurnItem::Error(_) => item.id() != self.message_id,
                _ => false,
            };
            if !admitted {
                return Err(denied_transcript_operation().into());
            }
            if matches!(item, TurnItem::AssistantMessage(_))
                && let Some((gate, expires_at)) = &self.disclosure_commit_gate
            {
                return self
                    .lease
                    .append_disclosed_reply_until(item, Arc::clone(gate), *expires_at)
                    .await;
            }
            self.lease.append_turn(item).await
        })
    }

    fn load_history<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<ConversationHistory>> {
        Box::pin(async move {
            self.check_session(sid)?;
            self.lease.load_history().await
        })
    }

    fn save_history<'a>(
        &'a self,
        _sid: &'a SessionId,
        _history: &'a ConversationHistory,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async { Err(denied_transcript_operation().into()) })
    }
}

impl AdmittedState<'_> {
    fn check_session(&self, sid: &SessionId) -> StateStoreResult<()> {
        if self.session != sid {
            return Err(denied_transcript_operation().into());
        }
        Ok(())
    }
}

struct AdmittedModel<'a> {
    inner: &'a dyn ModelProvider,
    lease: &'a dyn PersonalTurnLease,
    provider: &'a ProviderId,
    model: &'a ModelId,
    direct_xai: bool,
    recall_provider_check: Option<PersonalRecallSendCheck>,
    persona_provider_check: Option<PersonalPersonaSendCheck>,
}

fn prepare_personal_request(request: &mut ModelRequest, direct_xai: bool) {
    // The session keeps its context reserve. Only the foreground root reply
    // delegates its length to xAI. Compaction requests have no turn identity.
    if direct_xai
        && request
            .identity
            .as_ref()
            .is_some_and(|id| id.agent == id.session)
    {
        request.max_output_tokens = None;
    }
    request.stream = None;
    request.identity = None;
}

impl ModelProvider for AdmittedModel<'_> {
    fn respond<'a>(&'a self, mut request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            self.lease.revalidate().await.map_err(|_| model_revoked())?;
            request.provider_id = Some(self.provider.clone());
            request.model_id = Some(self.model.clone());
            prepare_personal_request(&mut request, self.direct_xai);
            let check = self.lease.provider_pre_send().ok_or_else(model_revoked)?;
            let disclosures = [
                self.recall_provider_check.clone(),
                self.persona_provider_check.clone(),
            ];
            let send_disclosures = disclosures.clone();
            let response = ExactRequestAdmission::with_scope(
                move || check() && send_disclosures.iter().flatten().all(|check| check()),
                async { self.inner.respond(request).await },
            )
            .await;
            let mut response = response.map_err(|error| {
                if ExactRequestAdmission::is_denied(&error) {
                    model_revoked()
                } else {
                    error
                }
            })?;
            if disclosures.iter().any(Option::is_some)
                && !tokio::task::spawn_blocking(move || {
                    disclosures.iter().flatten().all(|check| check())
                })
                .await
                .unwrap_or(false)
            {
                return Err(model_revoked());
            }
            self.lease.revalidate().await.map_err(|_| model_revoked())?;
            response.reasoning = None;
            Ok(response)
        })
    }
}

fn unbound() -> RuntimeError {
    RuntimeError::Trust {
        detail: "personal UIA binding is unavailable for this canonical root".to_owned(),
    }
}

fn unavailable() -> CoreError {
    CoreError::TurnRejected("personal UIA turn admission unavailable".to_owned())
}

fn recall_unavailable() -> CoreError {
    CoreError::TurnRejected("personal recall processor admission unavailable".to_owned())
}

fn persona_unavailable() -> CoreError {
    CoreError::TurnRejected("personal persona processor admission unavailable".to_owned())
}

fn denied_transcript_operation() -> SessionStoreError {
    SessionStoreError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "operation is outside the personal transcript admission",
    ))
}

fn model_revoked() -> ModelError {
    ModelError::Auth {
        message: "personal UIA turn admission unavailable".to_owned(),
    }
}

#[test]
fn only_direct_xai_foreground_replies_omit_the_output_limit() {
    let request = ModelRequest::new(
        harw_extension_api::types::LoadedInstructions::default(),
        Vec::new(),
        ConversationHistory::new(),
        Vec::new(),
    )
    .with_max_output_tokens(Some(8192));
    let prepare = |api: &str, endpoint: &str, agent: Option<&str>| {
        let mut outgoing = request.clone();
        outgoing.identity = agent.map(|id| harw_core::RequestIdentity {
            session: "root".to_owned(),
            agent: id.to_owned(),
            role: "user-interface".to_owned(),
        });
        prepare_personal_request(
            &mut outgoing,
            harw_provider_http::is_direct_xai(api, endpoint),
        );
        assert!(outgoing.identity.is_none());
        outgoing.max_output_tokens
    };
    let direct = "https://api.x.ai/v1";
    for api in ["openai-chat", "openai-responses"] {
        assert_eq!(prepare(api, direct, Some("root")), None);
        assert_eq!(prepare(api, direct, None), Some(8192));
        assert_eq!(prepare(api, direct, Some("child")), Some(8192));
        for other in [
            "https://demo.services.ai.azure.com/openai/v1",
            "https://api.x.ai.invalid/v1",
            "http://127.0.0.1:8080/v1",
        ] {
            assert_eq!(prepare(api, other, Some("root")), Some(8192));
        }
    }
    assert_eq!(prepare("anthropic", direct, Some("root")), Some(8192));
}
