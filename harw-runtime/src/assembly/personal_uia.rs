//! Foreground compose for an explicitly mounted personal UIA.

use std::num::NonZeroU64;
use std::sync::Arc;

use harw_context::SectionName;
use harw_core::cancel::{CancelReason, CancelToken};
use harw_core::compaction::estimate_history_tokens;
use harw_core::state_store::{StateStoreError, StateStoreResult};
use harw_core::turn_loop::{PersonalTurnPurpose, TurnControl, TurnInput, TurnOutcome, run_turn};
use harw_core::{
    AgentSession, AutoCompactPolicy, CompactDecision, ConversationHistory, CoreError, CoreResult,
    ModelError, ModelFuture, ModelProvider, ModelRequest, ModelStreamEvent, SessionActivation,
    StateStore, StreamSink, ToolProfile, compact_for_budget_cancellable,
};
use harw_extension_api::{ExtFuture, ExtensionRegistryBuilder};
use harw_protocol::items::{ContentPart, TurnItem};
use harw_protocol::session_wire::Cursor;
use harw_protocol::uia::{AssistantInstanceRef, DefinitionRef, is_safe_display_name};
use harw_provider_http::ExactRequestAdmission;
use harw_session_store::SessionStoreError;
use harw_types::{AgentRole, ContentDigest, ItemId, ModelId, ProviderId, SessionId};

use super::{
    FIXED_CONTEXT_OVERHEAD_TOKENS, RuntimeAssembly, configured_compaction_ceiling,
    context_budget_for_window, session_model_limits,
};
use crate::{RuntimeError, RuntimeResult};

pub mod data;
mod interaction;
pub mod persona;
pub mod recall;
use data::{PersonalDataSection, PersonalDataSendCheck, PreparedPersonalData};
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

/// Blocking check of the sender and of every disclosure of one model call.
type SendCheck = Arc<dyn Fn() -> bool + Send + Sync>;
/// Opens the receiver of one provisional reply.
type OpenReply = Arc<dyn Fn(SendCheck) -> StreamSink + Send + Sync>;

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
    /// Also present for a definition that declares a name but no persona.
    installed_name: Option<String>,
    /// Consumed by the next compose call, so no name reaches a later turn.
    next_name: Option<String>,
    /// Consumed like the name, so no receiver reaches a later turn.
    next_reply: Option<OpenReply>,
    policy: AutoCompactPolicy,
    checkpoint: Option<PersonalCheckpoint>,
}

/// Private memory of this composer, never stored, logged or exposed: the
/// compacted form of the first `covered` items of the canonical transcript.
struct PersonalCheckpoint {
    covered: usize,
    digest: ContentDigest,
    items: Vec<TurnItem>,
}

impl PersonalCheckpoint {
    /// The compacted items and everything after them. `None` if the covered
    /// part of `full` is no longer the one that was compacted.
    fn view(&self, full: &[TurnItem]) -> Option<ConversationHistory> {
        let (covered, later) = full.split_at_checked(self.covered)?;
        (covered_digest(covered)? == self.digest).then(|| {
            ConversationHistory::from_items(self.items.iter().chain(later).cloned().collect())
        })
    }
}

/// Digest over the IDs and contents of transcript items.
fn covered_digest(items: &[TurnItem]) -> Option<ContentDigest> {
    Some(ContentDigest::of(&serde_json::to_vec(items).ok()?))
}

/// Explicit context projections for one personal turn. A persona disclosure
/// can accompany a separately approved memory recall.
pub struct PersonalContextDisclosure {
    pub persona: PreparedPersonalPersona,
    pub recall: Option<PreparedPersonalRecall>,
}

/// Everything one foreground turn may disclose beyond its conversation.
/// Without any part the turn equals [`PersonalUiaComposer::compose`].
#[derive(Default)]
pub struct PersonalTurnDisclosure {
    pub recall: Option<PreparedPersonalRecall>,
    pub persona: Option<PreparedPersonalPersona>,
    pub data: Option<PreparedPersonalData>,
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
            SectionName::try_new(TurnControl::PERSONAL_DATA_SECTION).map_err(|_| unbound())?,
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
        let policy = AutoCompactPolicy::for_context_window(limits.context_window)
            .with_absolute_ceiling(Some(configured_compaction_ceiling(&self.config)))
            .with_output_reserve(limits.output_reserve_tokens())
            .with_fixed_overhead(FIXED_CONTEXT_OVERHEAD_TOKENS);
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
        .with_auto_compact(Some(policy))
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
        let installed = self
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
            });
        // The runtime view carries the name only together with a persona.
        let installed_name = installed
            .and_then(|_| self.config_agents.agent_irs.get(&binding.definition.id))
            .and_then(|definition| definition.name.clone())
            .filter(|name| is_safe_display_name(name));
        let persona = installed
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
            installed_name,
            next_name: None,
            next_reply: None,
            policy,
            checkpoint: None,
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

    /// Resolve the effective persona for one purpose with the owner's edits.
    /// This local computation confers no permission to send it.
    ///
    /// # Errors
    /// Rejects unavailable persona metadata and invalid effective fields.
    pub fn persona_projection(
        &self,
        purpose: PersonalTurnPurpose,
        edits: &persona::PersonalPersonaOverrides,
    ) -> CoreResult<persona::PersonalPersonaProjection> {
        self.persona
            .as_ref()
            .ok_or_else(persona_unavailable)?
            .at(edits, purpose.into(), jiff::Timestamp::now())
            .map_err(|_| persona_unavailable())
    }

    /// The owner's confirmed name, or else the name of the installed definition.
    /// This local lookup needs no persona and confers no permission to send one.
    #[must_use]
    pub fn display_name<'a>(
        &'a self,
        edits: &'a persona::PersonalPersonaOverrides,
    ) -> Option<&'a str> {
        edits.name().or(self.installed_name.as_deref())
    }

    /// Set the approved display name for the next composed turn only. Every
    /// call replaces the previous value, also with `None`.
    pub fn name_next_turn(&mut self, name: Option<&str>) {
        self.next_name = name.map(str::to_owned);
    }

    /// Show the reply text of the next composed turn while it is written.
    /// `open` is called once per foreground model call. Its blocking check must
    /// hold before any text of this turn is shown. The text is provisional,
    /// only the committed message counts. Every call replaces the previous
    /// value, also with `None`.
    pub fn stream_next_turn(&mut self, open: Option<OpenReply>) {
        self.next_reply = open;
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

    /// Bind further approved data sections to this exact foreground request.
    /// Only the exact configured HTTP route can receive them.
    ///
    /// # Errors
    /// Rejects an empty list, a withdrawn section, a noncanonical message or
    /// an unsupported provider.
    pub async fn prepare_data(
        &mut self,
        expected_head: Cursor,
        purpose: PersonalTurnPurpose,
        message: &PersonalTurnMessage,
        sections: Vec<PersonalDataSection>,
    ) -> CoreResult<PreparedPersonalData> {
        if expected_head.live != 0 || message.text.trim().is_empty() {
            return Err(data_unavailable());
        }
        let turn = BoundPersonalRecall {
            binding: self.binding.clone(),
            expected_head,
            message_id: message.id.clone(),
            message_digest: ContentDigest::of(message.text.as_bytes()),
            provider: self.provider_id.clone(),
            model: self.model_id.clone(),
            purpose,
            processor_route: self
                .recall_processor_route()
                .ok_or_else(data_unavailable)?
                .to_owned(),
        };
        tokio::task::spawn_blocking(move || PreparedPersonalData::prepare(turn, sections))
            .await
            .map_err(|_| data_unavailable())?
            .map_err(|_| data_unavailable())
    }

    /// Compose one authorized foreground reply in the canonical transcript.
    ///
    /// The trusted coordinator supplies the authority for the authenticated
    /// caller on this request and independently admits delivery and transcript
    /// reads. Live reply text leaves only through [`Self::stream_next_turn`].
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
            PersonalTurnDisclosure::default(),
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
            PersonalTurnDisclosure {
                recall: Some(recall),
                ..Default::default()
            },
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
            PersonalTurnDisclosure {
                recall: disclosure.recall,
                persona: Some(disclosure.persona),
                data: None,
            },
        )
        .await
    }

    /// Compose with every separately prepared disclosure of this turn.
    ///
    /// # Errors
    /// Rejects a mismatched or withdrawn disclosure and any normal turn error.
    pub async fn compose_with_disclosure(
        &mut self,
        authority: &dyn PersonalTurnAuthority,
        expected_head: Cursor,
        purpose: PersonalTurnPurpose,
        message: PersonalTurnMessage,
        cancel: CancelToken,
        disclosure: PersonalTurnDisclosure,
    ) -> CoreResult<TurnOutcome> {
        self.compose_inner(
            authority,
            expected_head,
            purpose,
            message,
            cancel,
            disclosure,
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
        PersonalTurnDisclosure {
            recall,
            persona,
            data,
        }: PersonalTurnDisclosure,
    ) -> CoreResult<TurnOutcome> {
        let name = self.next_name.take();
        let live = self.next_reply.take();
        if expected_head.live != 0 || message.text.trim().is_empty() {
            return Err(CoreError::TurnRejected(
                "personal compose requires a foreground message and durable transcript head"
                    .to_owned(),
            ));
        }
        let mut control = TurnControl::new()
            .with_cancel(cancel.clone())
            .with_personal_message(&self.session, purpose, message.id.clone())?;
        if let Some(name) = &name {
            control = control.with_personal_name(name)?;
        }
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
        let (data_provider_check, disclosure_commit_gate) = if let Some(data) = data {
            let processor = self.recall_processor_route().ok_or_else(data_unavailable)?;
            let (fragments, current, commit) = data
                .for_turn(&check, processor, disclosure_commit_gate)
                .map_err(|_| data_unavailable())?;
            let before = Arc::clone(&current);
            if !tokio::task::spawn_blocking(move || before())
                .await
                .unwrap_or(false)
            {
                return Err(data_unavailable());
            }
            for fragment in fragments {
                control = control.with_personal_data(fragment)?;
            }
            (Some(current), commit)
        } else {
            (None, disclosure_commit_gate)
        };
        let lease = authority.acquire(check).await.map_err(|_| unavailable())?;
        lease.revalidate().await.map_err(|_| unavailable())?;
        let model = AdmittedModel {
            inner: self.provider.as_ref(),
            lease: lease.as_ref(),
            provider: &self.provider_id,
            model: &self.model_id,
            direct_xai: self.direct_xai,
            recall_provider_check,
            persona_provider_check,
            data_provider_check,
            live,
        };
        let full = lease.load_history().await.map_err(transcript_unavailable)?;
        // `run_turn` sees only the compacted view, so the whole transcript is
        // checked here, before any model call.
        if full.items().iter().any(|item| item.id() == &message.id) {
            return Err(CoreError::TurnRejected(
                "personal message ID already exists in this transcript".to_owned(),
            ));
        }
        if let Some(reason) = compact_view(
            &mut self.session,
            &mut self.checkpoint,
            self.policy,
            &model,
            &full,
            &message.text,
            &cancel,
        )
        .await?
        {
            // `run_turn` stores the user message first. A stop before it
            // leaves the transcript as it was.
            return Ok(TurnOutcome::Cancelled { reason });
        }
        let state = AdmittedState {
            session: &self.binding.canonical_session,
            message_id: &message.id,
            message_digest,
            lease: lease.as_ref(),
            disclosure_commit_gate,
            view: self.checkpoint.as_ref(),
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

/// Compact what the model will see of an overlong transcript. The stored
/// transcript is never changed. Returns the reason of a stop during this step.
///
/// # Errors
/// Rejects an admission that ended meanwhile. A failed summary is no error,
/// the turn then continues with the history as it was.
async fn compact_view(
    session: &mut AgentSession,
    checkpoint: &mut Option<PersonalCheckpoint>,
    policy: AutoCompactPolicy,
    model: &AdmittedModel<'_>,
    full: &ConversationHistory,
    text: &str,
    cancel: &CancelToken,
) -> CoreResult<Option<CancelReason>> {
    let above_threshold = |session: &AgentSession| {
        let tokens = estimate_history_tokens(session.history(), session.token_calibration());
        policy.decide(tokens, false).should_compact()
    };
    let known = checkpoint
        .as_ref()
        .and_then(|saved| saved.view(full.items()));
    let mut view = if let Some(view) = known {
        view
    } else {
        *checkpoint = None;
        full.clone()
    };
    session.set_auto_compact(Some(policy));
    // Compaction never touches the current turn. The new message starts it,
    // under a temporary ID that leaves this function with no checkpoint.
    let temporary = view.push_user_text(text);
    *session.history_mut() = view;
    if !above_threshold(session) {
        return Ok(None);
    }
    let outcome = compact_for_budget_cancellable(
        session,
        model,
        policy.regular_target_tokens(),
        0,
        Some(CompactDecision::BudgetExceeded),
        cancel,
    )
    .await;
    let compacted = match outcome {
        Err(CoreError::Model(ModelError::Cancelled)) => {
            return Ok(Some(cancel.reason().unwrap_or(CancelReason::User)));
        }
        Ok(outcome) if !outcome.no_op => match session.history().items().split_last() {
            Some((last, items)) if last.id() == &temporary => {
                covered_digest(full.items()).map(|digest| PersonalCheckpoint {
                    covered: full.len(),
                    digest,
                    items: items.to_vec(),
                })
            }
            _ => None,
        },
        _ => None,
    };
    // Core turns a refused summary call into a no-op, so an admission that
    // ended during the call has to end the turn here.
    model.lease.revalidate().await.map_err(|_| unavailable())?;
    if compacted.is_some() {
        *checkpoint = compacted;
    }
    if let Some(reason) = cancel.reason() {
        return Ok(Some(reason));
    }
    if above_threshold(session) {
        // With a policy the turn loop refuses a request that exceeds the
        // window by its own estimate. After a failed compaction the provider
        // decides instead. The next message sets the policy again.
        session.set_auto_compact(None);
    }
    Ok(None)
}

struct AdmittedState<'a> {
    session: &'a SessionId,
    message_id: &'a ItemId,
    message_digest: ContentDigest,
    lease: &'a dyn PersonalTurnLease,
    disclosure_commit_gate: Option<DisclosureCommit>,
    /// Replaces the covered start of the loaded history, never the stored one.
    view: Option<&'a PersonalCheckpoint>,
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
            let full = self.lease.load_history().await?;
            match self.view {
                Some(view) => view
                    .view(full.items())
                    .ok_or_else(|| denied_transcript_operation().into()),
                None => Ok(full),
            }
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
    data_provider_check: Option<PersonalDataSendCheck>,
    live: Option<OpenReply>,
}

/// Returns whether this is the foreground root reply. Compaction requests have
/// no turn identity.
fn prepare_personal_request(request: &mut ModelRequest, direct_xai: bool) -> bool {
    let foreground = request
        .identity
        .as_ref()
        .is_some_and(|id| id.agent == id.session);
    // The session keeps its context reserve. Only the foreground root reply
    // delegates its length to xAI.
    if direct_xai && foreground {
        request.max_output_tokens = None;
    }
    request.stream = None;
    request.identity = None;
    foreground
}

/// Pass on reply text only, never reasoning, tool or usage events.
fn text_only(sink: StreamSink) -> StreamSink {
    StreamSink::new(move |event| {
        if let ModelStreamEvent::TextDelta(text) = event
            && !text.is_empty()
        {
            sink.emit(ModelStreamEvent::TextDelta(text));
        }
    })
}

impl ModelProvider for AdmittedModel<'_> {
    fn respond<'a>(&'a self, mut request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            self.lease.revalidate().await.map_err(|_| model_revoked())?;
            request.provider_id = Some(self.provider.clone());
            request.model_id = Some(self.model.clone());
            let foreground = prepare_personal_request(&mut request, self.direct_xai);
            let check = self.lease.provider_pre_send().ok_or_else(model_revoked)?;
            let disclosures = [
                self.recall_provider_check.clone(),
                self.persona_provider_check.clone(),
                self.data_provider_check.clone(),
            ];
            if foreground && let Some(open) = &self.live {
                let (check, shown) = (Arc::clone(&check), disclosures.clone());
                request.stream = Some(text_only(open(Arc::new(move || {
                    check() && shown.iter().flatten().all(|check| check())
                }))));
            }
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

fn data_unavailable() -> CoreError {
    CoreError::TurnRejected("personal data processor admission unavailable".to_owned())
}

fn transcript_unavailable(error: StateStoreError) -> CoreError {
    match error {
        StateStoreError::SessionStore(error) => CoreError::SessionStore(error),
        _ => CoreError::TurnRejected("personal history load failed".to_owned()),
    }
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use harw_core::ModelResponse;
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, CoordinatorRef,
    };
    use harw_types::{NodeId, TenantId};
    use tokio::sync::Notify;

    use super::*;
    use crate::{EntryKind, ModelSource, RuntimeSpec, RuntimeStores, load_config_with_agents};

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const PROVIDER: &str = "fixture-provider";
    const MODEL: &str = "fixture-model";
    const SUMMARY: &str = "They planned the raised garden beds.";
    const REPLY: &str = "Fixture reply.";
    const TURNS: usize = 300;

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[derive(Clone, Copy)]
    enum OnSummary {
        Answer,
        Fail,
        Hold,
    }

    struct Call {
        compaction: bool,
        session: Option<SessionId>,
        provider: Option<ProviderId>,
        model: Option<ModelId>,
        history: String,
        streamed: bool,
    }

    struct Model {
        calls: Mutex<Vec<Call>>,
        on_summary: Mutex<OnSummary>,
        started: Notify,
        release: Notify,
    }

    impl Model {
        /// For each call so far, whether it asked for a summary.
        fn compactions(&self) -> Vec<bool> {
            lock(&self.calls)
                .iter()
                .map(|call| call.compaction)
                .collect()
        }
    }

    impl ModelProvider for Model {
        fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
            Box::pin(async move {
                let compaction = harw_core::is_compaction_call();
                lock(&self.calls).push(Call {
                    compaction,
                    session: harw_core::current_session_id(),
                    provider: request.provider_id.clone(),
                    model: request.model_id.clone(),
                    history: serde_json::to_string(request.history.items())?,
                    streamed: request.stream.is_some(),
                });
                if let Some(stream) = &request.stream {
                    for event in [
                        ModelStreamEvent::TextDelta("Fixture ".to_owned()),
                        ModelStreamEvent::ReasoningDelta("hidden".to_owned()),
                        ModelStreamEvent::TextDelta(String::new()),
                        ModelStreamEvent::TextDelta("reply.".to_owned()),
                    ] {
                        stream.emit(event);
                    }
                }
                if !compaction {
                    return Ok(ModelResponse::text(REPLY));
                }
                let on_summary = *lock(&self.on_summary);
                match on_summary {
                    OnSummary::Answer => {}
                    OnSummary::Fail => {
                        return Err(ModelError::RequestFailed("fixture failure".to_owned()));
                    }
                    OnSummary::Hold => {
                        self.started.notify_one();
                        self.release.notified().await;
                    }
                }
                Ok(ModelResponse::text(SUMMARY))
            })
        }
    }

    #[derive(Clone)]
    struct Transcript {
        rows: Arc<Mutex<Vec<TurnItem>>>,
        live: Arc<AtomicBool>,
    }

    impl Transcript {
        fn long() -> Self {
            let mut history = ConversationHistory::new();
            for n in 0..TURNS {
                history.push_user_text(format!(
                    "Question number {n} about the garden and the plants that grow in it."
                ));
                history.push_assistant_text(
                    format!("Answer number {n} about the garden, its soil and its raised beds."),
                    None,
                );
            }
            Self {
                rows: Arc::new(Mutex::new(history.items().to_vec())),
                live: Arc::new(AtomicBool::new(true)),
            }
        }

        fn stored(&self) -> Result<Vec<String>> {
            Ok(lock(&self.rows)
                .iter()
                .map(serde_json::to_string)
                .collect::<std::result::Result<_, _>>()?)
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
            Box::pin(async {
                if self.live.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(unbound())
                }
            })
        }

        fn provider_pre_send(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
            let live = Arc::clone(&self.live);
            Some(Arc::new(move || live.load(Ordering::SeqCst)))
        }

        fn load_history(&self) -> ExtFuture<'_, StateStoreResult<ConversationHistory>> {
            Box::pin(async { Ok(ConversationHistory::from_items(lock(&self.rows).clone())) })
        }

        fn append_turn<'a>(&'a self, item: &'a TurnItem) -> ExtFuture<'a, StateStoreResult<()>> {
            Box::pin(async {
                lock(&self.rows).push(item.clone());
                Ok(())
            })
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        composer: PersonalUiaComposer,
        model: Arc<Model>,
        transcript: Transcript,
    }

    impl Fixture {
        /// The compaction threshold is about 9,000 tokens, or 27 KB of text.
        fn new(on_summary: OnSummary) -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let home = dir.path().join("home");
            let project = dir.path().join("project");
            let profile = home.join("profiles/default");
            for path in [
                project.clone(),
                profile.join("agents/fixture-uia"),
                profile.join("providers"),
                profile.join("models"),
            ] {
                std::fs::create_dir_all(path)?;
            }
            std::fs::write(project.join("Cargo.toml"), "[workspace]\n")?;
            let definition_id = "harwness.agent.fixture-uia@1";
            std::fs::write(
                profile.join("agents/fixture-uia/definition.toml"),
                format!(
                    "schema = 'harwness.agent/v1'\nid = '{definition_id}'\nversion = '1.0.0'\n\
                     role = 'user-interface'\nspecialization = 'terminal-ui'\n"
                ),
            )?;
            std::fs::write(
                profile.join("config.toml"),
                format!(
                    "active_uia_definition = '{definition_id}'\n\
                     default_provider = '{PROVIDER}'\ndefault_model = '{MODEL}'\n"
                ),
            )?;
            std::fs::write(
                profile.join(format!("providers/{PROVIDER}.toml")),
                format!(
                    "name = '{PROVIDER}'\napi = 'openai-chat'\n\
                     base_url = 'http://127.0.0.1:11434/v1'\nauth_header = 'none'\n"
                ),
            )?;
            std::fs::write(
                profile.join(format!("models/{MODEL}.toml")),
                format!(
                    "id = '{MODEL}'\nprovider = '{PROVIDER}'\n\
                     context_window = 16384\nmax_tokens = 1024\n"
                ),
            )?;
            let spec = RuntimeSpec {
                entry: EntryKind::OneShot,
                home,
                cwd: project,
                principal: harw_types::Principal::trusted_ingress(
                    harw_types::PrincipalKind::Human,
                    "fixture",
                    harw_types::IngressSurface::Tui,
                    harw_types::PermissionTier::Owner,
                ),
                mode_override: None,
                active_agent: None,
                reasoning_effort: None,
                approval_override: None,
                model_override: None,
                embedded: None,
                child_backend: None,
            };
            let (_, definitions, _) = load_config_with_agents(&spec)?;
            let snapshot = definitions
                .executable_agents
                .get(definition_id)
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
                    id: definition_id.to_owned(),
                    revision: NonZeroU64::MIN,
                    digest: snapshot
                        .snapshot_id()
                        .to_string()
                        .parse::<ContentDigest>()?,
                },
                config_revision: NonZeroU64::MIN,
            };
            let model = Arc::new(Model {
                calls: Mutex::default(),
                on_summary: Mutex::new(on_summary),
                started: Notify::new(),
                release: Notify::new(),
            });
            let assembly = RuntimeAssembly::builder(spec)
                .model(ModelSource::Override(model.clone()))
                .stores(RuntimeStores {
                    state_store: Arc::new(harw_core::InMemoryStateStore::new()),
                    job_store: None,
                    approval_store: None,
                })
                .personal_compose(
                    binding.clone(),
                    ProviderId::from(PROVIDER),
                    ModelId::from(MODEL),
                )
                .build()?;
            Ok(Self {
                _dir: dir,
                composer: assembly.new_personal_composer(binding)?,
                model,
                transcript: Transcript::long(),
            })
        }

        async fn send(&mut self, text: &str) -> CoreResult<TurnOutcome> {
            self.send_as(ItemId::new(), text, CancelToken::new()).await
        }

        async fn send_as(
            &mut self,
            id: ItemId,
            text: &str,
            cancel: CancelToken,
        ) -> CoreResult<TurnOutcome> {
            self.composer
                .compose(
                    &self.transcript,
                    Cursor::start(1),
                    PersonalTurnPurpose::Converse,
                    PersonalTurnMessage {
                        id,
                        text: text.to_owned(),
                    },
                    cancel,
                )
                .await
        }
    }

    #[tokio::test]
    async fn a_very_long_transcript_is_answered_and_stays_complete() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        let original = fixture.transcript.stored()?;
        assert!(matches!(
            fixture.send("First new message").await?,
            TurnOutcome::Completed
        ));
        assert_eq!(fixture.model.compactions(), [true, false]);
        {
            let calls = lock(&fixture.model.calls);
            for call in calls.iter() {
                assert_eq!(
                    call.session.as_ref(),
                    Some(&fixture.composer.binding().canonical_session)
                );
                assert_eq!(
                    call.provider.as_ref().map(ProviderId::as_str),
                    Some(PROVIDER)
                );
                assert_eq!(call.model.as_ref().map(ModelId::as_str), Some(MODEL));
            }
            // The unsent message is never part of a summary.
            assert!(!calls[0].history.contains("First new message"));
            assert!(calls[1].history.contains(SUMMARY));
            assert!(calls[1].history.contains("First new message"));
            assert!(!calls[1].history.contains("Question number 0 "));
        }
        let stored = fixture.transcript.stored()?;
        assert_eq!(stored.len(), original.len() + 2);
        assert_eq!(stored[..original.len()], original[..]);
        assert!(stored[original.len()].contains("First new message"));
        assert!(stored[original.len() + 1].contains(REPLY));

        // The second message reuses the checkpoint.
        fixture.send("Second new message").await?;
        assert_eq!(fixture.model.compactions(), [true, false, false]);
        let calls = lock(&fixture.model.calls);
        for expected in [SUMMARY, "First new message", REPLY, "Second new message"] {
            assert!(calls[2].history.contains(expected), "{expected}");
        }
        assert!(!calls[2].history.contains("Question number 0 "));
        Ok(())
    }

    #[tokio::test]
    async fn only_the_reply_text_of_the_selected_turn_is_shown_live() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let checks: Arc<Mutex<Vec<SendCheck>>> = Arc::default();
        let (events, opened) = (Arc::clone(&seen), Arc::clone(&checks));
        fixture
            .composer
            .stream_next_turn(Some(Arc::new(move |check: SendCheck| {
                lock(&opened).push(check);
                let events = Arc::clone(&events);
                StreamSink::new(move |event| lock(&events).push(event))
            })));
        fixture.send("First new message").await?;
        fixture.send("Second new message").await?;
        assert_eq!(fixture.model.compactions(), [true, false, false]);
        let streamed: Vec<_> = lock(&fixture.model.calls)
            .iter()
            .map(|call| call.streamed)
            .collect();
        assert_eq!(streamed, [false, true, false]);
        assert_eq!(
            *lock(&seen),
            ["Fixture ", "reply."].map(|text| ModelStreamEvent::TextDelta(text.to_owned()))
        );
        let checks = lock(&checks);
        assert_eq!(checks.len(), 1);
        assert!(checks[0]());
        fixture.transcript.live.store(false, Ordering::SeqCst);
        assert!(!checks[0]());
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_covered_item_drops_the_checkpoint() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        fixture.send("First new message").await?;
        if let Some(TurnItem::UserMessage(first)) = lock(&fixture.transcript.rows).first_mut() {
            first.content = vec![ContentPart::Text {
                text: "Another first question".to_owned(),
            }];
        }
        fixture.send("Second new message").await?;
        assert_eq!(fixture.model.compactions(), [true, false, true, false]);
        assert!(
            lock(&fixture.model.calls)[2]
                .history
                .contains("Another first question")
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_id_from_the_covered_part_is_refused_without_a_call() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        let known = lock(&fixture.transcript.rows)[10].id().clone();
        for expected in [Vec::new(), vec![true, false]] {
            let before = fixture.transcript.stored()?;
            let refused = fixture
                .send_as(known.clone(), "Again", CancelToken::new())
                .await;
            assert!(matches!(
                refused,
                Err(CoreError::TurnRejected(text))
                    if text == "personal message ID already exists in this transcript"
            ));
            assert_eq!(fixture.model.compactions(), expected);
            assert_eq!(fixture.transcript.stored()?, before);
            if expected.is_empty() {
                fixture.send("First new message").await?;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_stop_ends_the_running_summary_and_stores_nothing() -> Result {
        let mut fixture = Fixture::new(OnSummary::Hold)?;
        let before = fixture.transcript.stored()?;
        let model = Arc::clone(&fixture.model);
        let cancel = CancelToken::new();
        let (outcome, ()) = tokio::join!(
            fixture.send_as(ItemId::new(), "Stopped message", cancel.clone()),
            async {
                model.started.notified().await;
                cancel.cancel(CancelReason::User);
            }
        );
        assert!(matches!(
            outcome?,
            TurnOutcome::Cancelled {
                reason: CancelReason::User
            }
        ));
        assert_eq!(fixture.transcript.stored()?, before);
        assert!(fixture.composer.checkpoint.is_none());

        *lock(&model.on_summary) = OnSummary::Answer;
        assert!(matches!(
            fixture.send("Next message").await?,
            TurnOutcome::Completed
        ));
        assert_eq!(model.compactions(), [true, true, false]);
        assert_eq!(fixture.transcript.stored()?.len(), before.len() + 2);
        assert!(!lock(&model.calls)[2].history.contains("Stopped message"));
        Ok(())
    }

    #[tokio::test]
    async fn a_revocation_during_the_summary_ends_the_turn() -> Result {
        let mut fixture = Fixture::new(OnSummary::Hold)?;
        let before = fixture.transcript.stored()?;
        let model = Arc::clone(&fixture.model);
        let live = Arc::clone(&fixture.transcript.live);
        let (outcome, ()) = tokio::join!(fixture.send("Revoked message"), async {
            model.started.notified().await;
            live.store(false, Ordering::SeqCst);
            model.release.notify_one();
        });
        assert!(outcome.is_err());
        assert_eq!(model.compactions(), [true]);
        assert_eq!(fixture.transcript.stored()?, before);
        assert!(fixture.composer.checkpoint.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_summary_still_gets_a_reply_and_is_tried_again() -> Result {
        let mut fixture = Fixture::new(OnSummary::Fail)?;
        let before = fixture.transcript.stored()?;
        assert!(matches!(
            fixture.send("First new message").await?,
            TurnOutcome::Completed
        ));
        assert_eq!(fixture.model.compactions(), [true, false]);
        assert!(fixture.composer.checkpoint.is_none());
        // The provider decides about this request, not an estimate.
        assert!(fixture.composer.session.auto_compact().is_none());
        let stored = fixture.transcript.stored()?;
        assert_eq!(stored.len(), before.len() + 2);
        assert_eq!(stored[..before.len()], before[..]);

        *lock(&fixture.model.on_summary) = OnSummary::Answer;
        fixture.send("Second new message").await?;
        assert_eq!(fixture.model.compactions(), [true, false, true, false]);
        assert!(fixture.composer.checkpoint.is_some());
        assert!(fixture.composer.session.auto_compact().is_some());
        Ok(())
    }

    #[tokio::test]
    async fn no_observer_or_store_receives_the_compacted_history() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        fixture.send("First new message").await?;
        let session = &fixture.composer.session;
        assert!(session.compaction_observer().is_none());
        assert!(session.tool_outcome_observer().is_none());
        assert!(session.agent_events().is_none());

        let message_id = ItemId::new();
        let state = AdmittedState {
            session: &fixture.composer.binding.canonical_session,
            message_id: &message_id,
            message_digest: ContentDigest::of(b"First new message"),
            lease: &fixture.transcript,
            disclosure_commit_gate: None,
            view: fixture.composer.checkpoint.as_ref(),
        };
        let before = fixture.transcript.stored()?;
        assert!(
            state
                .save_history(state.session, session.history())
                .await
                .is_err()
        );
        assert_eq!(fixture.transcript.stored()?, before);
        // A changed covered part is refused instead of shown.
        assert!(state.load_history(state.session).await.is_ok());
        lock(&fixture.transcript.rows).remove(0);
        assert!(state.load_history(state.session).await.is_err());
        Ok(())
    }
}
