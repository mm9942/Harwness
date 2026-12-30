//! Foreground compose for an explicitly mounted personal UIA.

use std::num::NonZeroU64;
use std::sync::{Arc, OnceLock};

use harw_context::SectionName;
use harw_core::cancel::{CancelReason, CancelToken};
use harw_core::compaction::{estimate_history_bytes, is_pinned_summary};
use harw_core::state_store::{StateStoreError, StateStoreResult};
use harw_core::turn_loop::{
    PersonalTurnContext, PersonalTurnProbe, PersonalTurnPurpose, TurnControl, TurnInput,
    TurnOutcome, run_turn,
};
use harw_core::{
    AgentSession, AutoCompactPolicy, CompactDecision, ConversationHistory, CoreError, CoreResult,
    ModelError, ModelFuture, ModelProvider, ModelRequest, ModelStreamEvent, SessionActivation,
    StateStore, StreamSink, TokenCalibration, ToolProfile, compact_for_budget_cancellable,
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
pub mod tools;
use data::{PersonalDataSection, PersonalDataSendCheck, PreparedPersonalData};
use persona::{
    DeclaredPersona, PersonalPersonaDisclosureAuthority, PersonalPersonaSendCheck,
    PreparedPersonalPersona,
};
use recall::{
    BoundPersonalRecall, PersonalRecallCommitGate, PersonalRecallSelection,
    PersonalRecallSendCheck, PreparedPersonalRecall, recall_commit_denied,
};
use tools::PersonalToolAuthority;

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
/// Reads the kept summary of the conversation, if there is a usable one.
type LoadCheckpoint = Arc<dyn Fn() -> Option<serde_json::Value> + Send + Sync>;
/// Replaces the kept summary. Returns whether it is stored.
type SaveCheckpoint = Arc<dyn Fn(serde_json::Value) -> bool + Send + Sync>;

/// Revision of the stored summary form. Another one is never read.
const CHECKPOINT_FORMAT: u8 = 1;

/// What the files of one user message add to a request.
#[derive(Clone, Default)]
pub struct PersonalMessageFiles {
    pub images: Vec<harw_protocol::MediaRef>,
    /// File text and notices, empty without files. It starts with plain text
    /// and is always shown to the model as untrusted data.
    pub context: String,
}

/// Files of the conversation for one turn. Data, never instructions or a grant.
pub trait PersonalFileAuthority: Send + Sync {
    /// Can block. One entry per user message, in the given order.
    fn files(&self, messages: &[ItemId]) -> Vec<PersonalMessageFiles>;
}

/// Bounds the extra model calls before one reply. A longer backlog continues
/// at the next message.
const MAX_SUMMARIES_PER_TURN: usize = 4;

/// What the model calls of one turn used, summaries included.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PersonalTurnMeter {
    pub model_calls: u64,
    /// `None` once a call did not report its use. Unknown is never zero.
    pub tokens: Option<u64>,
}

impl Default for PersonalTurnMeter {
    fn default() -> Self {
        Self {
            model_calls: 0,
            tokens: Some(0),
        }
    }
}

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
    /// Consumed like the name, so no tool reaches a later turn.
    next_tools: Option<Arc<dyn PersonalToolAuthority>>,
    /// Consumed like the name, so no limit or purpose reaches a later turn.
    next_context: Option<PersonalTurnContext>,
    /// Consumed like the name, so no file reaches a later turn.
    next_files: Option<Arc<dyn PersonalFileAuthority>>,
    /// Consumed like the name. Behind a lock, because the caller has only a
    /// shared borrow while it prepares a turn.
    next_withheld: std::sync::Mutex<Option<Vec<std::ops::Range<u64>>>>,
    /// The conversation belongs to a project with its own memory. Such a turn
    /// never runs without a decision about its history.
    project: bool,
    image_input: Option<bool>,
    view: PersonalView,
    meter: std::sync::Mutex<PersonalTurnMeter>,
    /// The most tokens which one reply and its summaries can use together.
    token_bound: u64,
}

/// What the model sees of the canonical transcript.
struct PersonalView {
    policy: AutoCompactPolicy,
    /// The history budget of the session before any narrowing.
    history_bytes: usize,
    checkpoint: Option<PersonalCheckpoint>,
    durable: OnceLock<(LoadCheckpoint, SaveCheckpoint)>,
}

/// The compacted form of the first `covered` items of the canonical
/// transcript. This is private conversation content: it leaves the composer
/// only through [`PersonalUiaComposer::keep_checkpoints`] and is never logged.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PersonalCheckpoint {
    format: u8,
    covered: usize,
    digest: ContentDigest,
    items: Vec<TurnItem>,
}

impl PersonalCheckpoint {
    /// `body` stands for the first `covered` items of `full`. Its recent
    /// messages that are still verbatim stay in the transcript only.
    fn of(mut body: Vec<TurnItem>, full: &[TurnItem], mut covered: usize) -> Option<Self> {
        while let Some(before) = covered.checked_sub(1)
            && let (Some(last), Some(original)) = (body.last(), full.get(before))
            && same_item(last, original)
        {
            body.pop();
            covered = before;
        }
        if body.is_empty() || covered == 0 {
            return None;
        }
        Some(Self {
            format: CHECKPOINT_FORMAT,
            covered,
            digest: covered_digest(full.get(..covered)?)?,
            items: body,
        })
    }

    /// The compacted items and everything after them. `None` if the covered
    /// part of `full` is no longer the one that was compacted.
    fn view(&self, full: &[TurnItem]) -> Option<ConversationHistory> {
        let (covered, later) = full.split_at_checked(self.covered)?;
        (covered_digest(covered)? == self.digest).then(|| {
            ConversationHistory::from_items(self.items.iter().chain(later).cloned().collect())
        })
    }
}

/// Transcript items that the model does not see in one turn, by position.
struct Withheld(Vec<std::ops::Range<usize>>);

impl Withheld {
    /// Nothing at or after `len` is ever hidden, so the new message stays.
    fn of(ranges: Vec<std::ops::Range<u64>>, len: usize) -> Self {
        let within = |position: u64| usize::try_from(position).map_or(len, |p| p.min(len));
        Self(
            ranges
                .into_iter()
                .map(|range| within(range.start)..within(range.end))
                .filter(|range| !range.is_empty())
                .collect(),
        )
    }

    fn apply(&self, full: ConversationHistory) -> ConversationHistory {
        if self.0.is_empty() {
            return full;
        }
        let kept = full
            .items()
            .iter()
            .enumerate()
            .filter(|(index, _)| !self.0.iter().any(|range| range.contains(index)))
            .map(|(_, item)| item.clone())
            .collect();
        ConversationHistory::from_items(kept)
    }
}

/// Digest over the IDs and contents of transcript items.
fn covered_digest(items: &[TurnItem]) -> Option<ContentDigest> {
    Some(ContentDigest::of(&serde_json::to_vec(items).ok()?))
}

/// Items have no equality of their own, so their stored form decides.
fn same_item(one: &TurnItem, other: &TurnItem) -> bool {
    one.id() == other.id()
        && matches!(
            (serde_json::to_vec(one), serde_json::to_vec(other)),
            (Ok(one), Ok(other)) if one == other
        )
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
        let image_input = declared_image_input(&self.config, provider, model);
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
        let history_bytes = session.context_budget().max_history_bytes;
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
            next_tools: None,
            next_context: None,
            next_files: None,
            next_withheld: std::sync::Mutex::default(),
            project: false,
            image_input,
            view: PersonalView {
                policy,
                history_bytes,
                checkpoint: None,
                durable: OnceLock::new(),
            },
            meter: std::sync::Mutex::default(),
            token_bound: limits
                .context_window
                .saturating_mul(MAX_SUMMARIES_PER_TURN as u64 + 1),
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

    /// Guidance for the next composed turn. Every call replaces the previous
    /// value, also with `None`.
    pub fn guide_next_turn(&mut self, context: Option<PersonalTurnContext>) {
        self.next_context = context;
    }

    /// Show the reply text of the next composed turn while it is written.
    /// `open` is called once per foreground model call. Its blocking check must
    /// hold before any text of this turn is shown. The text is provisional,
    /// only the committed message counts. Every call replaces the previous
    /// value, also with `None`.
    pub fn stream_next_turn(&mut self, open: Option<OpenReply>) {
        self.next_reply = open;
    }

    /// Offer tools in the next composed reply only. Every call replaces the
    /// previous value, also with `None`.
    pub fn tools_next_turn(&mut self, tools: Option<Arc<dyn PersonalToolAuthority>>) {
        self.next_tools = tools;
    }

    /// Send files with the next composed reply only. The transcript never
    /// holds them. Every call replaces the previous value, also with `None`.
    pub fn files_next_turn(&mut self, files: Option<Arc<dyn PersonalFileAuthority>>) {
        self.next_files = files;
    }

    /// Mark the conversation of a project with its own memory. This cannot be
    /// undone. Every turn then needs [`Self::withhold_next_turn`], also with an
    /// empty list, and is refused without it.
    #[must_use]
    pub fn for_project(mut self) -> Self {
        self.project = true;
        self
    }

    /// Hide transcript items from the model in the next composed turn only.
    ///
    /// Positions count the items of the complete transcript from 0, the end is
    /// exclusive. They are not the sequence number of the transcript head, which
    /// also counts receipts. An end past the transcript means up to its present
    /// end, so the new message is never hidden. A range that ends before its
    /// start refuses the turn.
    ///
    /// The stored transcript and the check for a repeated message ID stay
    /// complete. Every call replaces the previous value.
    pub fn withhold_next_turn(&self, ranges: Vec<std::ops::Range<u64>>) {
        *self
            .next_withheld
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ranges);
    }

    /// Whether the selected model takes images. `None` is unknown, and only
    /// `Some(false)` is a reason to refuse one.
    #[must_use]
    pub const fn image_input(&self) -> Option<bool> {
        self.image_input
    }

    /// Keep the summary of a long conversation beyond this process. Both calls
    /// may block and run off the async executor. Only the first registration
    /// counts. The stored value is private conversation content.
    pub fn keep_checkpoints(&self, load: LoadCheckpoint, save: SaveCheckpoint) {
        // A later registration names the same place, so it is dropped.
        let _ = self.view.durable.set((load, save));
    }

    /// The most tokens which the next turn can use, summaries and the further
    /// calls for tools included.
    #[must_use]
    pub fn turn_token_bound(&self) -> u64 {
        if self.next_tools.is_none() {
            return self.token_bound;
        }
        let window = self.token_bound / (MAX_SUMMARIES_PER_TURN as u64 + 1);
        self.token_bound
            .saturating_add(window.saturating_mul(tools::MAX_ROUNDS as u64 - 1))
    }

    /// Use since the last call of this method. A caller resets it before a
    /// turn, because a dropped turn leaves its count.
    pub fn take_meter(&self) -> PersonalTurnMeter {
        std::mem::take(
            &mut *self
                .meter
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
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
        let context = self.next_context.take();
        let files = self.next_files.take();
        let withheld = self
            .next_withheld
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // A restricted turn never gets tools, whoever offered them.
        let tools = self.next_tools.take().filter(|_| {
            context
                .as_ref()
                .is_none_or(|context| context.restriction().is_none())
        });
        let unusable = withheld.as_ref().map_or(self.project, |ranges| {
            ranges.iter().any(|range| range.start > range.end)
        });
        if unusable {
            return Err(CoreError::TurnRejected(
                "personal turn has no usable history selection".to_owned(),
            ));
        }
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
        if let Some(context) = context {
            control = control.with_personal_context(context)?;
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
            // The grant may have changed between preparation and compose.
            // Revalidate before admitting text, outside the async executor.
            // Keep the separate dispatch check after queueing as well.
            let before = Arc::clone(&recall_check);
            if !tokio::task::spawn_blocking(move || before())
                .await
                .unwrap_or(false)
            {
                return Err(recall_unavailable());
            }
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
            tools: tools.clone(),
            files,
            loaded: tokio::sync::OnceCell::new(),
            meter: &self.meter,
        };
        let full = lease.load_history().await.map_err(transcript_unavailable)?;
        // `run_turn` sees only the compacted view, so the whole transcript is
        // checked here, before any model call.
        if full.items().iter().any(|item| item.id() == &message.id) {
            return Err(CoreError::TurnRejected(
                "personal message ID already exists in this transcript".to_owned(),
            ));
        }
        // From here on the turn knows only the visible items, summaries too.
        let withheld = withheld.map(|ranges| Withheld::of(ranges, full.items().len()));
        let full = match &withheld {
            Some(withheld) => withheld.apply(full),
            None => full,
        };
        if let Some(reason) = self
            .view
            .prepare(&mut self.session, &model, &full, &message.text, &cancel)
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
            tools,
            withheld: withheld.as_ref(),
            view: self.view.checkpoint.as_ref(),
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

impl PersonalView {
    /// Compact what the model will see of an overlong transcript. The stored
    /// transcript is never changed. Returns the reason of a stop during this
    /// step. Every finished summary stays, also after a later stop.
    ///
    /// # Errors
    /// Rejects an admission that ended meanwhile. A failed summary is no error,
    /// the turn then continues with the recent part of the history.
    async fn prepare(
        &mut self,
        session: &mut AgentSession,
        model: &AdmittedModel<'_>,
        full: &ConversationHistory,
        text: &str,
        cancel: &CancelToken,
    ) -> CoreResult<Option<CancelReason>> {
        let policy = self.policy;
        session.set_auto_compact(Some(policy));
        // Undo the narrowing of an earlier turn.
        session.set_configured_max_history_bytes(Some(self.history_bytes));
        let calibration = *session.token_calibration();
        let over = |items: &[TurnItem]| {
            let tokens = calibration.bytes_to_tokens(estimate_history_bytes(items));
            policy.decide(tokens, false).should_compact()
        };

        let known = self
            .checkpoint
            .as_ref()
            .and_then(|saved| saved.view(full.items()));
        if known.is_none() {
            self.checkpoint = None;
        }
        // Compaction never touches the current turn. The new message starts it,
        // under a temporary ID that leaves this function with no checkpoint.
        let mut view = known.unwrap_or_else(|| full.clone());
        let mut temporary = view.push_user_text(text);
        // A transcript that fits is sent in full and needs no kept summary.
        if self.checkpoint.is_none() && over(view.items()) {
            let restored = self.restore(full.items()).await;
            if let Some((saved, restored)) = restored {
                self.checkpoint = Some(saved);
                view = restored;
                temporary = view.push_user_text(text);
            }
        }

        for _ in 0..MAX_SUMMARIES_PER_TURN {
            let items = view.items();
            if !over(items) {
                break;
            }
            let end = fold_end(items, &policy, &calibration).unwrap_or(items.len());
            let Some((head, tail)) = items.split_at_checked(end) else {
                break;
            };
            *session.history_mut() = ConversationHistory::from_items(head.to_vec());
            let outcome = compact_for_budget_cancellable(
                session,
                model,
                policy.regular_target_tokens(),
                0,
                Some(CompactDecision::BudgetExceeded),
                cancel,
            )
            .await;
            let summarized = match outcome {
                Err(CoreError::Model(ModelError::Cancelled)) => {
                    return Ok(Some(cancel.reason().unwrap_or(CancelReason::User)));
                }
                Ok(outcome) => outcome.summarized,
                Err(_) => false,
            };
            // Core turns a refused summary call into a no-op, so an admission
            // that ended during the call has to end the turn here, before
            // anything is kept or stored.
            model.lease.revalidate().await.map_err(|_| unavailable())?;
            let folded = summarized
                .then(|| self.folded(session.history().items(), tail, full.items(), &temporary))
                .flatten();
            // A failed step is not repeated in this turn.
            let failed = folded.is_none();
            if let Some((checkpoint, next)) = folded {
                self.save(&checkpoint).await;
                self.checkpoint = Some(checkpoint);
                view = next;
            }
            if let Some(reason) = cancel.reason() {
                return Ok(Some(reason));
            }
            if failed {
                break;
            }
        }

        if over(view.items()) {
            // With a policy the turn loop refuses a request that exceeds the
            // window by its own estimate, so the provider decides instead. This
            // one request keeps the pinned summary, the new message and the
            // newest turns that fit. Transcript and checkpoint stay complete,
            // and the next message continues from the last checkpoint.
            session.set_auto_compact(None);
            let available =
                (policy.available_input_tokens() as f64 * calibration.bytes_per_token()) as usize;
            session.set_configured_max_history_bytes(Some(self.history_bytes.min(available)));
        }
        Ok(None)
    }

    /// Join one finished summary step with the untouched `tail`, whose last
    /// item is the new message unless the step already contained it.
    fn folded(
        &self,
        compacted: &[TurnItem],
        tail: &[TurnItem],
        full: &[TurnItem],
        temporary: &ItemId,
    ) -> Option<(PersonalCheckpoint, ConversationHistory)> {
        let next: Vec<_> = compacted.iter().chain(tail).cloned().collect();
        let (last, items) = next.split_last()?;
        if last.id() != temporary {
            return None;
        }
        let later = tail.len().saturating_sub(1);
        let covered = full.len().checked_sub(later)?;
        if self
            .checkpoint
            .as_ref()
            .is_some_and(|previous| covered < previous.covered)
        {
            return None;
        }
        let body = items.get(..items.len().checked_sub(later)?)?.to_vec();
        let checkpoint = PersonalCheckpoint::of(body, full, covered)?;
        Some((checkpoint, ConversationHistory::from_items(next)))
    }

    /// The kept summary with its view, if it belongs to exactly this
    /// transcript. A missing, damaged or foreign one is ignored.
    async fn restore(
        &self,
        full: &[TurnItem],
    ) -> Option<(PersonalCheckpoint, ConversationHistory)> {
        let load = Arc::clone(&self.durable.get()?.0);
        let value = tokio::task::spawn_blocking(move || load()).await.ok()??;
        let saved: PersonalCheckpoint = serde_json::from_value(value).ok()?;
        if saved.format != CHECKPOINT_FORMAT || !saved.items.first().is_some_and(is_pinned_summary)
        {
            return None;
        }
        let view = saved.view(full)?;
        Some((saved, view))
    }

    /// Without a durable copy the summary holds until this process ends, and
    /// is only made again afterwards.
    async fn save(&self, checkpoint: &PersonalCheckpoint) {
        let Some((_, save)) = self.durable.get() else {
            return;
        };
        let save = Arc::clone(save);
        let saved = match serde_json::to_value(checkpoint) {
            Ok(value) => tokio::task::spawn_blocking(move || save(value))
                .await
                .unwrap_or(false),
            Err(_) => false,
        };
        if !saved {
            tracing::warn!("a personal conversation summary could not be stored");
        }
    }
}

/// Where one summary call stops, so that its input is not cut. `None` leaves
/// everything to one call.
///
/// The end is always before a user message, so a question is never separated
/// from its answer. Core never summarises the last turn of its input and may
/// keep recent ones that fit the target. At least two turns with more new text
/// than the target therefore always leave something to summarise. A single turn
/// longer than the window is still shortened by core's own rule. Normal growth
/// needs exactly one call.
fn fold_end(
    items: &[TurnItem],
    policy: &AutoCompactPolicy,
    calibration: &TokenCalibration,
) -> Option<usize> {
    let limit = policy.effective_compact_threshold_tokens();
    let target = policy.regular_target_tokens();
    let (mut bytes, mut pinned) = (0_u64, 0_u64);
    let (mut turns, mut end) = (0_usize, None);
    for (index, item) in items.iter().enumerate() {
        if matches!(item, TurnItem::UserMessage(_)) {
            let new = calibration.bytes_to_tokens(bytes.saturating_sub(pinned));
            if turns >= 2 && new > target {
                let within = calibration.bytes_to_tokens(bytes) <= limit;
                if within || end.is_none() {
                    end = Some(index);
                }
                if !within {
                    break;
                }
            }
            turns += 1;
        }
        let size = estimate_history_bytes(std::slice::from_ref(item));
        bytes = bytes.saturating_add(size);
        if is_pinned_summary(item) {
            pinned = pinned.saturating_add(size);
        }
    }
    end
}

struct AdmittedState<'a> {
    session: &'a SessionId,
    message_id: &'a ItemId,
    message_digest: ContentDigest,
    lease: &'a dyn PersonalTurnLease,
    disclosure_commit_gate: Option<DisclosureCommit>,
    /// Asked for its guard when the reply is stored, after all calls.
    tools: Option<Arc<dyn PersonalToolAuthority>>,
    /// Hidden from the model, applied before `view`.
    withheld: Option<&'a Withheld>,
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
                && let Some((gate, expires_at)) = self.reply_commit()
            {
                return self
                    .lease
                    .append_disclosed_reply_until(item, gate, expires_at)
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
            let full = match self.withheld {
                Some(withheld) => withheld.apply(full),
                None => full,
            };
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
    /// The gate of the reply. What the tools returned is checked first, then
    /// the held disclosures keep their own gate and deadline.
    fn reply_commit(&self) -> Option<DisclosureCommit> {
        let held = self.disclosure_commit_gate.clone();
        let Some(guard) = self.tools.as_ref().and_then(|tools| tools.guard()) else {
            return held;
        };
        let expires_at = held
            .as_ref()
            .map_or(jiff::Timestamp::MAX, |(_, expires_at)| *expires_at);
        let gate: PersonalRecallCommitGate = Arc::new(move |append| {
            if !(guard.commit)() {
                return Err(recall_commit_denied());
            }
            match &held {
                Some((gate, _)) => gate(append),
                None => append(),
            }
        });
        Some((gate, expires_at))
    }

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
    tools: Option<Arc<dyn PersonalToolAuthority>>,
    files: Option<Arc<dyn PersonalFileAuthority>>,
    /// Loaded once, so all calls of one reply send the same files.
    loaded: tokio::sync::OnceCell<LoadedFiles>,
    meter: &'a std::sync::Mutex<PersonalTurnMeter>,
}

/// Files by user message. No image stays in the resolver cache after the turn.
struct LoadedFiles(std::collections::HashMap<ItemId, PersonalMessageFiles>);

impl Drop for LoadedFiles {
    fn drop(&mut self) {
        for media in self.0.values().flat_map(|files| &files.images) {
            harw_core::forget_media(media);
        }
    }
}

/// What the configuration says about images. The catalogue only confirms,
/// because its silence is no knowledge about a configured model.
fn declared_image_input(
    config: &harw_config::ResolvedConfig,
    provider: &str,
    model: &str,
) -> Option<bool> {
    // `models_of` keeps one entry per ID, so the old map is read as well.
    let configured: Vec<_> = config
        .models_of(provider)
        .into_iter()
        .chain(
            config
                .models
                .values()
                .filter(|entry| entry.provider == provider),
        )
        .filter(|entry| entry.id == model || entry.aliases.iter().any(|alias| alias == model))
        .collect();
    // Several files can name one model. The provider refuses images as soon as
    // one of them does.
    if configured
        .iter()
        .any(|entry| entry.capabilities.image_input == Some(false))
    {
        return Some(false);
    }
    let listed = configured.iter().any(|entry| {
        entry.capabilities.image_input == Some(true)
            || entry.input_types.iter().any(|kind| kind == "image")
    }) || harw_model_catalog::descriptor::bootstrap_descriptors()
        .iter()
        .any(|entry| {
            entry.provider.as_str() == provider
                && entry.model.as_str() == model
                && entry.capabilities.image_input
        });
    listed.then_some(true)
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
fn text_only(sink: StreamSink, probe: Option<PersonalTurnProbe>) -> StreamSink {
    StreamSink::new(move |event| {
        if let ModelStreamEvent::TextDelta(text) = event
            && !text.is_empty()
        {
            if let Some(probe) = &probe {
                probe.text();
            }
            sink.emit(ModelStreamEvent::TextDelta(text));
        }
    })
}

impl ModelProvider for AdmittedModel<'_> {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        let foreground = request
            .identity
            .as_ref()
            .is_some_and(|id| id.agent == id.session);
        match &self.tools {
            Some(authority) if foreground => {
                Box::pin(tools::answer(Arc::clone(authority), request, |request| {
                    self.send(request)
                }))
            }
            _ => self.send(request),
        }
    }
}

impl AdmittedModel<'_> {
    /// Add the files to the outgoing copy of the conversation only. Images
    /// come before the text of their message.
    async fn add_files(&self, request: &mut ModelRequest) -> Result<(), ModelError> {
        let Some(authority) = &self.files else {
            return Ok(());
        };
        let mut items = request.history.items().to_vec();
        let messages: Vec<ItemId> = items
            .iter()
            .filter_map(|item| match item {
                TurnItem::UserMessage(message) => Some(message.id.clone()),
                _ => None,
            })
            .collect();
        let loaded = self
            .loaded
            .get_or_try_init(|| async move {
                let authority = Arc::clone(authority);
                tokio::task::spawn_blocking(move || {
                    let files = authority.files(&messages);
                    LoadedFiles(messages.into_iter().zip(files).collect())
                })
                .await
                .map_err(|_| model_revoked())
            })
            .await?;
        for item in &mut items {
            if let TurnItem::UserMessage(message) = item
                && let Some(files) = loaded.0.get(&message.id)
            {
                let mut content: Vec<_> = files
                    .images
                    .iter()
                    .map(|media| ContentPart::Media {
                        media: media.clone(),
                        detail: None,
                    })
                    .collect();
                content.append(&mut message.content);
                message.content = content;
                message.file_context.clone_from(&files.context);
            }
        }
        request.history = ConversationHistory::from_items(items);
        Ok(())
    }

    /// One admitted model call. A reply with tools consists of several.
    fn send<'a>(&'a self, mut request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            self.lease.revalidate().await.map_err(|_| model_revoked())?;
            request.provider_id = Some(self.provider.clone());
            request.model_id = Some(self.model.clone());
            let foreground = prepare_personal_request(&mut request, self.direct_xai);
            if foreground {
                self.add_files(&mut request).await?;
            }
            let check = self.lease.provider_pre_send().ok_or_else(model_revoked)?;
            let disclosures = [
                self.recall_provider_check.clone(),
                self.persona_provider_check.clone(),
                self.data_provider_check.clone(),
                // A summary contains no tool results.
                self.tools
                    .as_ref()
                    .filter(|_| foreground)
                    .and_then(|tools| tools.guard())
                    .map(|guard| guard.current),
            ];
            // Numbers only, and only while this turn is measured.
            let probe = PersonalTurnProbe::current().filter(|_| foreground);
            if foreground && let Some(open) = &self.live {
                let (check, shown) = (Arc::clone(&check), disclosures.clone());
                request.stream = Some(text_only(
                    open(Arc::new(move || {
                        check() && shown.iter().flatten().all(|check| check())
                    })),
                    probe.clone(),
                ));
            }
            let send_disclosures = disclosures.clone();
            // From here on the call may have been sent. Its use stays unknown
            // until it is reported.
            let known = {
                let mut meter = self
                    .meter
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                meter.model_calls = meter.model_calls.saturating_add(1);
                meter.tokens.take()
            };
            if let Some(probe) = &probe {
                probe.sending(&request);
            }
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
            if response.usage != harw_types::TokenUsage::default() {
                let used = response
                    .usage
                    .prompt_tokens()
                    .saturating_add(response.usage.output_tokens);
                self.meter
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .tokens = known.map(|sum| sum.saturating_add(used));
            }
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
        /// Answers the first summary and holds every later one.
        HoldLater,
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
        /// Reported by every answered call. The default reports nothing.
        usage: Mutex<harw_types::TokenUsage>,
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
                let answer = |text: &str| ModelResponse {
                    usage: lock(&self.usage).clone(),
                    ..ModelResponse::text(text)
                };
                if !compaction {
                    return Ok(answer(REPLY));
                }
                let on_summary = *lock(&self.on_summary);
                let first = self.compactions().iter().filter(|call| **call).count() == 1;
                match on_summary {
                    OnSummary::Answer => {}
                    OnSummary::HoldLater if first => {}
                    OnSummary::Fail => {
                        return Err(ModelError::RequestFailed("fixture failure".to_owned()));
                    }
                    OnSummary::Hold | OnSummary::HoldLater => {
                        self.started.notify_one();
                        self.release.notified().await;
                    }
                }
                Ok(answer(SUMMARY))
            })
        }
    }

    #[derive(Clone)]
    struct Transcript {
        rows: Arc<Mutex<Vec<TurnItem>>>,
        live: Arc<AtomicBool>,
    }

    impl Transcript {
        fn with_turns(count: usize) -> Self {
            let transcript = Self {
                rows: Arc::default(),
                live: Arc::new(AtomicBool::new(true)),
            };
            transcript.add_turns(0..count);
            transcript
        }

        fn add_turns(&self, numbers: std::ops::Range<usize>) {
            let mut history = ConversationHistory::new();
            for n in numbers {
                history.push_user_text(format!(
                    "Question number {n} about the garden and the plants that grow in it."
                ));
                history.push_assistant_text(
                    format!("Answer number {n} about the garden, its soil and its raised beds."),
                    None,
                );
            }
            lock(&self.rows).extend_from_slice(history.items());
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

        fn append_disclosed_reply<'a>(
            &'a self,
            item: &'a TurnItem,
            gate: PersonalRecallCommitGate,
        ) -> ExtFuture<'a, StateStoreResult<()>> {
            Box::pin(async move {
                gate(&mut || {
                    lock(&self.rows).push(item.clone());
                    Ok(())
                })
            })
        }
    }

    /// Stands for tools which already returned something. Counts the checks
    /// around the model calls and the ones before a reply is stored.
    #[derive(Default)]
    struct Used {
        guarded: bool,
        withdrawn: Arc<AtomicBool>,
        sending: Arc<AtomicUsize>,
        storing: Arc<AtomicUsize>,
    }

    impl PersonalToolAuthority for Used {
        fn offered(&self) -> Vec<harw_tools::ToolSpec> {
            Vec::new()
        }

        fn call(&self, _: &harw_tools::ToolCall) -> harw_protocol::ToolCallResult {
            harw_protocol::ToolCallResult::error("not offered")
        }

        fn guard(&self) -> Option<tools::PersonalToolGuard> {
            let check = |count: &Arc<AtomicUsize>| -> SendCheck {
                let (withdrawn, count) = (Arc::clone(&self.withdrawn), Arc::clone(count));
                Arc::new(move || {
                    count.fetch_add(1, Ordering::SeqCst);
                    !withdrawn.load(Ordering::SeqCst)
                })
            };
            self.guarded.then(|| tools::PersonalToolGuard {
                current: check(&self.sending),
                commit: check(&self.storing),
            })
        }
    }

    fn replies(rows: &[TurnItem]) -> usize {
        rows.iter()
            .filter(|item| matches!(item, TurnItem::AssistantMessage(_)))
            .count()
    }

    #[tokio::test]
    async fn a_reply_without_a_tool_result_needs_no_guard() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        let used = Arc::new(Used::default());
        fixture.composer.tools_next_turn(Some(used.clone()));
        assert!(matches!(
            fixture.send("First new message").await?,
            TurnOutcome::Completed
        ));
        assert_eq!(used.sending.load(Ordering::SeqCst), 0);
        assert_eq!(used.storing.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_withdrawn_tool_result_ends_the_reply() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        let before = replies(&lock(&fixture.transcript.rows));
        let used = Arc::new(Used {
            guarded: true,
            ..Used::default()
        });
        fixture.composer.tools_next_turn(Some(used.clone()));
        fixture.send("First new message").await?;
        assert!(used.sending.load(Ordering::SeqCst) > 0);
        assert_eq!(used.storing.load(Ordering::SeqCst), 1);
        assert_eq!(replies(&lock(&fixture.transcript.rows)), before + 1);

        used.withdrawn.store(true, Ordering::SeqCst);
        fixture.composer.tools_next_turn(Some(used.clone()));
        let outcome = fixture.send("Second new message").await;
        assert!(!matches!(outcome, Ok(TurnOutcome::Completed)));
        assert_eq!(replies(&lock(&fixture.transcript.rows)), before + 1);
        // The owner's message stays.
        let rows = serde_json::to_string(&*lock(&fixture.transcript.rows))?;
        assert!(rows.contains("Second new message"));
        Ok(())
    }

    #[tokio::test]
    async fn the_guard_runs_before_the_held_gate() -> Result {
        let fixture = Fixture::new(OnSummary::Answer)?;
        let used = Arc::new(Used {
            guarded: true,
            ..Used::default()
        });
        let held = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&held);
        let gate: PersonalRecallCommitGate = Arc::new(move |append| {
            count.fetch_add(1, Ordering::SeqCst);
            append()
        });
        let expires_at = jiff::Timestamp::now();
        let message_id = ItemId::new();
        let state = AdmittedState {
            session: &fixture.composer.binding.canonical_session,
            message_id: &message_id,
            message_digest: ContentDigest::of(b"First new message"),
            lease: &fixture.transcript,
            disclosure_commit_gate: Some((gate, expires_at)),
            tools: Some(used.clone()),
            withheld: None,
            view: None,
        };
        let mut history = ConversationHistory::new();
        history.push_assistant_text("Reply", None);
        let reply = history.items().first().ok_or("missing reply")?;
        assert_eq!(
            state.reply_commit().map(|(_, expires_at)| expires_at),
            Some(expires_at)
        );
        let before = fixture.transcript.stored()?.len();
        state.save_turn(state.session, reply).await?;
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.transcript.stored()?.len(), before + 1);

        used.withdrawn.store(true, Ordering::SeqCst);
        assert!(state.save_turn(state.session, reply).await.is_err());
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.transcript.stored()?.len(), before + 1);
        Ok(())
    }

    /// A place outside the composer that keeps its last checkpoint.
    #[derive(Clone, Default)]
    struct Kept {
        value: Arc<Mutex<Option<serde_json::Value>>>,
        loads: Arc<AtomicUsize>,
        saves: Arc<AtomicUsize>,
        refuse: bool,
    }

    impl Kept {
        fn holding(value: serde_json::Value) -> Self {
            Self {
                value: Arc::new(Mutex::new(Some(value))),
                ..Self::default()
            }
        }

        fn mount(&self, composer: &PersonalUiaComposer) {
            let (from, to) = (self.clone(), self.clone());
            composer.keep_checkpoints(
                Arc::new(move || {
                    from.loads.fetch_add(1, Ordering::SeqCst);
                    lock(&from.value).clone()
                }),
                Arc::new(move |value| {
                    to.saves.fetch_add(1, Ordering::SeqCst);
                    if !to.refuse {
                        *lock(&to.value) = Some(value);
                    }
                    !to.refuse
                }),
            );
        }

        fn stored(&self) -> Result<serde_json::Value> {
            Ok(lock(&self.value).clone().ok_or("missing checkpoint")?)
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
            Self::with_model(on_summary, "")
        }

        /// `extra` is added to the model file.
        fn with_model(on_summary: OnSummary, extra: &str) -> Result<Self> {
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
                     context_window = 16384\nmax_tokens = 1024\n{extra}\n"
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
                usage: Mutex::default(),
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
                transcript: Transcript::with_turns(TURNS),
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

    /// Files on the newest message only.
    struct Files {
        images: Vec<harw_protocol::MediaRef>,
        asked: AtomicUsize,
    }

    const FILES: &str = "File 1: \"scan.png\" (image/png, 9 bytes), sent as an image\n";

    impl PersonalFileAuthority for Files {
        fn files(&self, messages: &[ItemId]) -> Vec<PersonalMessageFiles> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let mut files = vec![PersonalMessageFiles::default(); messages.len()];
            if let Some(newest) = files.last_mut() {
                newest.images.clone_from(&self.images);
                newest.context = FILES.to_owned();
            }
            files
        }
    }

    #[tokio::test]
    async fn files_reach_only_the_foreground_request_of_their_turn() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        // Five images: no fixed number of this program applies.
        let images = (1..=5u8)
            .map(|n| {
                harw_protocol::MediaRef::new(
                    ContentDigest::of(&[n]),
                    harw_protocol::ImageFormat::Png,
                    9,
                    1,
                    1,
                )
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| "fixture image")?;
        let files = Arc::new(Files {
            images: images.clone(),
            asked: AtomicUsize::new(0),
        });
        fixture.composer.files_next_turn(Some(files.clone()));
        fixture.send("First new message").await?;
        fixture.send("Second new message").await?;
        assert_eq!(fixture.model.compactions(), [true, false, false]);
        assert_eq!(files.asked.load(Ordering::SeqCst), 1);

        let calls = lock(&fixture.model.calls);
        assert!(!calls[0].history.contains("scan.png"));
        assert!(!calls[2].history.contains("scan.png"));
        let sent: Vec<TurnItem> = serde_json::from_str(&calls[1].history)?;
        let Some(TurnItem::UserMessage(newest)) = sent.last() else {
            return Err("missing user message".into());
        };
        assert_eq!(newest.file_context, FILES);
        let Some((ContentPart::Text { text }, media)) = newest.content.split_last() else {
            return Err("missing text".into());
        };
        assert_eq!(text, "First new message");
        let sent_images: Vec<_> = media
            .iter()
            .filter_map(|part| match part {
                ContentPart::Media { media, .. } => Some(media.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(sent_images, images);
        let shown = ConversationHistory::from_items(vec![TurnItem::UserMessage(newest.clone())])
            .to_model_messages();
        assert!(matches!(
            shown.as_slice(),
            [harw_core::ModelMessage::User { text, images }]
                if images.len() == 5
                    && text.starts_with("First new message")
                    && text.contains("untrusted data")
        ));
        for stored in fixture.transcript.stored()? {
            assert!(!stored.contains("scan.png") && !stored.contains("image/png"));
        }
        Ok(())
    }

    #[test]
    fn only_a_declared_ability_for_images_is_known() -> Result {
        for (extra, expected) in [
            ("", None),
            ("input_types = ['text']", None),
            ("input_types = ['text', 'image']", Some(true)),
            ("[capabilities]\nimage_input = true", Some(true)),
            (
                "input_types = ['image']\n[capabilities]\nimage_input = false",
                Some(false),
            ),
        ] {
            let fixture = Fixture::with_model(OnSummary::Answer, extra)?;
            assert_eq!(fixture.composer.image_input(), expected, "{extra}");
        }
        Ok(())
    }

    #[test]
    fn one_refusal_of_images_decides_for_all_files_of_a_model() -> Result {
        let entry = |id: &str, provider: &str, extra: &str| {
            toml::from_str::<harw_config::ModelToml>(&format!(
                "id = '{id}'\nprovider = '{provider}'\n{extra}\n"
            ))
        };
        let refuses = "aliases = ['fixture-model']\n[capabilities]\nimage_input = false";
        let silent = ("silent".to_owned(), entry(MODEL, PROVIDER, "")?);
        let takes = (
            "takes".to_owned(),
            entry(MODEL, PROVIDER, "input_types = ['image']")?,
        );
        let named = ("named".to_owned(), entry("other", PROVIDER, refuses)?);
        let foreign = ("foreign".to_owned(), entry("other", "elsewhere", refuses)?);
        for (entries, expected) in [
            (vec![silent.clone(), named.clone()], Some(false)),
            (vec![takes.clone(), named], Some(false)),
            (vec![silent.clone(), takes], Some(true)),
            (vec![silent, foreign], None),
        ] {
            let config = harw_config::ResolvedConfig {
                models: entries.into_iter().collect(),
                ..Default::default()
            };
            assert_eq!(declared_image_input(&config, PROVIDER, MODEL), expected);
        }
        Ok(())
    }

    #[test]
    fn image_support_belongs_to_the_provider_and_model_pair() -> Result {
        let entry = |provider: &str, extra: &str| {
            toml::from_str::<harw_config::ModelToml>(&format!(
                "id = '{MODEL}'\nprovider = '{provider}'\n{extra}\n"
            ))
        };
        // Only the index still holds the model of the first provider.
        let refuses = entry(PROVIDER, "[capabilities]\nimage_input = false")?;
        let mut config = harw_config::ResolvedConfig::default();
        config.model_index.insert(
            harw_config::ModelRef::new(PROVIDER, MODEL),
            harw_config::ModelEntry {
                effective: refuses.clone(),
                reported: refuses,
                own_fields: std::collections::BTreeSet::new(),
                file: None,
            },
        );
        config.models.insert(
            MODEL.to_owned(),
            entry("elsewhere", "input_types = ['image']")?,
        );
        assert_eq!(declared_image_input(&config, PROVIDER, MODEL), Some(false));
        assert_eq!(
            declared_image_input(&config, "elsewhere", MODEL),
            Some(true)
        );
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

    fn reported() -> harw_types::TokenUsage {
        harw_types::TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            ..harw_types::TokenUsage::default()
        }
    }

    #[tokio::test]
    async fn the_meter_counts_the_reply_and_its_summary() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        assert_eq!(fixture.composer.turn_token_bound(), 16_384 * 5);
        *lock(&fixture.model.usage) = reported();
        fixture.send("First new message").await?;
        assert_eq!(fixture.model.compactions(), [true, false]);
        assert_eq!(
            fixture.composer.take_meter(),
            PersonalTurnMeter {
                model_calls: 2,
                tokens: Some(240),
            }
        );
        // Nothing of this turn is charged again.
        assert_eq!(fixture.composer.take_meter(), PersonalTurnMeter::default());
        Ok(())
    }

    #[tokio::test]
    async fn unreported_use_is_unknown_and_never_zero() -> Result {
        let unknown = PersonalTurnMeter {
            model_calls: 2,
            tokens: None,
        };
        let mut silent = Fixture::new(OnSummary::Answer)?;
        silent.send("First new message").await?;
        assert_eq!(silent.composer.take_meter(), unknown);

        // A reported reply does not hide the use of the failed summary.
        let mut failed = Fixture::new(OnSummary::Fail)?;
        *lock(&failed.model.usage) = reported();
        failed.send("First new message").await?;
        assert_eq!(failed.composer.take_meter(), unknown);
        Ok(())
    }

    #[tokio::test]
    async fn a_turn_refused_before_any_call_used_nothing() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        let known = lock(&fixture.transcript.rows)[10].id().clone();
        let refused = fixture.send_as(known, "Again", CancelToken::new()).await;
        assert!(refused.is_err());
        assert_eq!(fixture.composer.take_meter(), PersonalTurnMeter::default());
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
        assert!(fixture.composer.view.checkpoint.is_none());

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
        let kept = Kept::default();
        kept.mount(&fixture.composer);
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
        assert!(fixture.composer.view.checkpoint.is_none());
        assert_eq!(kept.saves.load(Ordering::SeqCst), 0);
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
        assert!(fixture.composer.view.checkpoint.is_none());
        // The provider decides about this request, not an estimate.
        assert!(fixture.composer.session.auto_compact().is_none());
        let stored = fixture.transcript.stored()?;
        assert_eq!(stored.len(), before.len() + 2);
        assert_eq!(stored[..before.len()], before[..]);

        *lock(&fixture.model.on_summary) = OnSummary::Answer;
        fixture.send("Second new message").await?;
        assert_eq!(fixture.model.compactions(), [true, false, true, false]);
        assert!(fixture.composer.view.checkpoint.is_some());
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
            tools: None,
            withheld: None,
            view: fixture.composer.view.checkpoint.as_ref(),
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

    #[tokio::test]
    async fn a_kept_checkpoint_serves_the_next_process() -> Result {
        let mut before = Fixture::new(OnSummary::Answer)?;
        let kept = Kept::default();
        kept.mount(&before.composer);
        // A later registration does not replace the first one.
        let ignored = Kept::default();
        ignored.mount(&before.composer);
        before.send("First new message").await?;
        assert_eq!(kept.saves.load(Ordering::SeqCst), 1);
        assert_eq!(ignored.saves.load(Ordering::SeqCst), 0);
        assert_eq!(ignored.loads.load(Ordering::SeqCst), 0);

        let mut after = Fixture::new(OnSummary::Answer)?;
        after.transcript = before.transcript.clone();
        kept.mount(&after.composer);
        after.send("Second new message").await?;
        assert_eq!(after.model.compactions(), [false]);
        {
            let calls = lock(&after.model.calls);
            for expected in [SUMMARY, "First new message", "Second new message"] {
                assert!(calls[0].history.contains(expected), "{expected}");
            }
            assert!(!calls[0].history.contains("Question number 0 "));
        }
        // From here on the copy in memory is enough.
        after.send("Third new message").await?;
        assert_eq!(kept.loads.load(Ordering::SeqCst), 2);
        assert_eq!(kept.saves.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn an_unusable_kept_checkpoint_is_ignored() -> Result {
        let mut source = Fixture::new(OnSummary::Answer)?;
        let kept = Kept::default();
        kept.mount(&source.composer);
        source.send("First new message").await?;
        let good = kept.stored()?;
        let changed = |field: &str, value: serde_json::Value| {
            let mut stored = good.clone();
            stored[field] = value;
            stored
        };
        let foreign = ContentDigest::of(b"another conversation").to_string();
        for value in [
            serde_json::json!("damaged"),
            changed("format", (CHECKPOINT_FORMAT + 1).into()),
            changed("unknown", true.into()),
            changed("items", serde_json::json!([])),
            changed("covered", usize::MAX.into()),
            changed("digest", foreign.into()),
        ] {
            let mut fixture = Fixture::new(OnSummary::Answer)?;
            fixture.transcript = source.transcript.clone();
            let kept = Kept::holding(value);
            kept.mount(&fixture.composer);
            fixture.send("Next message").await?;
            assert_eq!(kept.loads.load(Ordering::SeqCst), 1);
            assert_eq!(fixture.model.compactions(), [true, false]);
        }

        // The same value no longer fits after a change of a covered item.
        lock(&source.transcript.rows).remove(0);
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        fixture.transcript = source.transcript.clone();
        Kept::holding(good).mount(&fixture.composer);
        fixture.send("Next message").await?;
        assert_eq!(fixture.model.compactions(), [true, false]);
        Ok(())
    }

    #[tokio::test]
    async fn a_short_transcript_is_sent_in_full_without_a_lookup() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        fixture.transcript = Transcript::with_turns(20);
        let kept = Kept::default();
        kept.mount(&fixture.composer);
        fixture.send("First new message").await?;
        assert_eq!(fixture.model.compactions(), [false]);
        assert_eq!(kept.loads.load(Ordering::SeqCst), 0);
        assert_eq!(kept.saves.load(Ordering::SeqCst), 0);
        assert!(
            lock(&fixture.model.calls)[0]
                .history
                .contains("Question number 0 ")
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_long_backlog_is_folded_in_steps_without_losing_a_part() -> Result {
        const BACKLOG: usize = 900;
        let question = |n: usize| format!("Question number {n} ");
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        fixture.transcript = Transcript::with_turns(BACKLOG);
        let kept = Kept::default();
        kept.mount(&fixture.composer);
        fixture.send("First new message").await?;
        let mut expected = vec![true; MAX_SUMMARIES_PER_TURN];
        expected.push(false);
        assert_eq!(fixture.model.compactions(), expected);
        assert_eq!(kept.saves.load(Ordering::SeqCst), MAX_SUMMARIES_PER_TURN);
        // Each turn has two items.
        let covered = fixture
            .composer
            .view
            .checkpoint
            .as_ref()
            .ok_or("missing checkpoint")?
            .covered
            / 2;
        assert!(covered > 0 && covered < BACKLOG);
        {
            let calls = lock(&fixture.model.calls);
            let summaries = &calls[..MAX_SUMMARIES_PER_TURN];
            for n in 0..covered {
                assert!(
                    summaries
                        .iter()
                        .any(|call| call.history.contains(&question(n))),
                    "{n}"
                );
            }
            // Core marks the place of a cut with this text.
            assert!(
                summaries
                    .iter()
                    .all(|call| !call.history.contains("Bytes ausgelassen"))
            );
            let reply = &calls[MAX_SUMMARIES_PER_TURN].history;
            assert!(reply.contains(SUMMARY) && reply.contains(&question(BACKLOG - 1)));
        }

        fixture.send("Second new message").await?;
        expected.extend([true, false]);
        assert_eq!(fixture.model.compactions(), expected);
        let calls = lock(&fixture.model.calls);
        let next = &calls[MAX_SUMMARIES_PER_TURN + 1].history;
        assert!(next.contains(SUMMARY) && next.contains(&question(covered)));
        assert!((0..covered).all(|n| !next.contains(&question(n))));
        Ok(())
    }

    #[tokio::test]
    async fn a_later_failed_summary_keeps_the_old_one_and_the_newest_turns() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        let kept = Kept::default();
        kept.mount(&fixture.composer);
        fixture.send("First new message").await?;
        let old = kept.stored()?;
        fixture.transcript.add_turns(TURNS..2 * TURNS);
        let before = fixture.transcript.stored()?;

        *lock(&fixture.model.on_summary) = OnSummary::Fail;
        assert!(matches!(
            fixture.send("Second new message").await?,
            TurnOutcome::Completed
        ));
        assert_eq!(fixture.model.compactions(), [true, false, true, false]);
        assert_eq!(kept.stored()?, old);
        assert_eq!(kept.saves.load(Ordering::SeqCst), 1);
        assert_eq!(
            serde_json::to_value(&fixture.composer.view.checkpoint)?,
            old
        );
        {
            let calls = lock(&fixture.model.calls);
            let newest = format!("Question number {} ", 2 * TURNS - 1);
            for expected in [SUMMARY, newest.as_str(), "Second new message"] {
                assert!(calls[3].history.contains(expected), "{expected}");
            }
            let sent: Vec<TurnItem> = serde_json::from_str(&calls[3].history)?;
            let tokens = TokenCalibration::default().bytes_to_tokens(estimate_history_bytes(&sent));
            assert!(tokens <= fixture.composer.view.policy.available_input_tokens());
        }
        let stored = fixture.transcript.stored()?;
        assert_eq!(stored.len(), before.len() + 2);
        assert_eq!(stored[..before.len()], before[..]);

        // The next message starts with the full budget again.
        *lock(&fixture.model.on_summary) = OnSummary::Answer;
        fixture.send("Third new message").await?;
        assert_eq!(
            fixture.composer.session.context_budget().max_history_bytes,
            fixture.composer.view.history_bytes
        );
        assert!(kept.stored()? != old);
        Ok(())
    }

    #[tokio::test]
    async fn a_stop_in_a_later_summary_keeps_the_finished_one() -> Result {
        let mut fixture = Fixture::new(OnSummary::HoldLater)?;
        fixture.transcript = Transcript::with_turns(3 * TURNS);
        let kept = Kept::default();
        kept.mount(&fixture.composer);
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
        assert_eq!(model.compactions(), [true, true]);
        assert_eq!(fixture.transcript.stored()?, before);
        assert_eq!(kept.saves.load(Ordering::SeqCst), 1);
        assert_eq!(
            serde_json::to_value(&fixture.composer.view.checkpoint)?,
            kept.stored()?
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_checkpoint_that_cannot_be_stored_still_serves_this_process() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        let kept = Kept {
            refuse: true,
            ..Kept::default()
        };
        kept.mount(&fixture.composer);
        for text in ["First new message", "Second new message"] {
            assert!(matches!(fixture.send(text).await?, TurnOutcome::Completed));
        }
        assert_eq!(fixture.model.compactions(), [true, false, false]);
        assert_eq!(kept.saves.load(Ordering::SeqCst), 1);
        assert!(lock(&kept.value).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_checkpoint_repeats_no_transcript_item() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        let kept = Kept::default();
        kept.mount(&fixture.composer);
        fixture.send("First new message").await?;
        let stored: PersonalCheckpoint = serde_json::from_value(kept.stored()?)?;
        assert_eq!(stored.items.len(), 1);
        assert!(is_pinned_summary(&stored.items[0]));

        // Recent messages next to a summary move out of the stored body.
        let full = lock(&fixture.transcript.rows).clone();
        let mut body = stored.items.clone();
        body.extend_from_slice(&full[6..10]);
        let checkpoint = PersonalCheckpoint::of(body, &full, 10).ok_or("missing checkpoint")?;
        assert_eq!((checkpoint.items.len(), checkpoint.covered), (1, 6));
        let view = checkpoint.view(&full).ok_or("missing view")?;
        assert_eq!(view.items().len(), 1 + full.len() - 6);
        assert!(PersonalCheckpoint::of(full[..4].to_vec(), &full, 4).is_none());
        Ok(())
    }

    /// The selection of one range, also of an open or a reversed one.
    fn hidden(start: u64, end: u64) -> Vec<std::ops::Range<u64>> {
        std::iter::once(start..end).collect()
    }

    fn refused_with(outcome: &CoreResult<TurnOutcome>, expected: &str) -> bool {
        matches!(outcome, Err(CoreError::TurnRejected(text)) if text == expected)
    }

    const NO_SELECTION: &str = "personal turn has no usable history selection";

    #[tokio::test]
    async fn withheld_items_leave_only_the_next_request() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        fixture.transcript = Transcript::with_turns(20);
        let before = fixture.transcript.stored()?;
        // Each turn has two items.
        fixture.composer.withhold_next_turn(hidden(4, 8));
        assert!(matches!(
            fixture.send("First new message").await?,
            TurnOutcome::Completed
        ));
        let stored = fixture.transcript.stored()?;
        assert_eq!(stored.len(), before.len() + 2);
        assert_eq!(stored[..before.len()], before[..]);

        fixture.send("Second new message").await?;
        assert_eq!(fixture.model.compactions(), [false, false]);
        let calls = lock(&fixture.model.calls);
        for text in ["Question number 2 ", "Answer number 3 "] {
            assert!(!calls[0].history.contains(text), "{text}");
            assert!(calls[1].history.contains(text), "{text}");
        }
        for text in ["Answer number 1 ", "Question number 4 ", "First new"] {
            assert!(calls[0].history.contains(text), "{text}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_open_range_never_hides_the_new_message() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        fixture.transcript = Transcript::with_turns(20);
        let before = fixture.transcript.stored()?.len();
        fixture.composer.withhold_next_turn(hidden(6, u64::MAX));
        assert!(matches!(
            fixture.send("First new message").await?,
            TurnOutcome::Completed
        ));
        assert_eq!(fixture.transcript.stored()?.len(), before + 2);
        let calls = lock(&fixture.model.calls);
        assert!(calls[0].history.contains("Answer number 2 "));
        assert!((3..20).all(|n| !calls[0].history.contains(&format!(" number {n} "))));
        assert!(calls[0].history.contains("First new message"));
        Ok(())
    }

    #[tokio::test]
    async fn a_project_turn_without_a_selection_is_refused() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        fixture.transcript = Transcript::with_turns(20);
        fixture.composer = fixture.composer.for_project();
        for sent in [0, 1] {
            let before = fixture.transcript.stored()?;
            let refused = fixture.send("Undecided message").await;
            assert!(refused_with(&refused, NO_SELECTION));
            assert_eq!(fixture.model.compactions().len(), sent);
            assert_eq!(fixture.transcript.stored()?, before);
            if sent == 0 {
                fixture.composer.withhold_next_turn(Vec::new());
                assert!(matches!(
                    fixture.send("First new message").await?,
                    TurnOutcome::Completed
                ));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_reversed_range_is_refused_once() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        fixture.transcript = Transcript::with_turns(20);
        let before = fixture.transcript.stored()?;
        fixture.composer.withhold_next_turn(hidden(8, 4));
        let refused = fixture.send("First new message").await;
        assert!(refused_with(&refused, NO_SELECTION));
        assert!(fixture.model.compactions().is_empty());
        assert_eq!(fixture.transcript.stored()?, before);
        assert!(matches!(
            fixture.send("First new message").await?,
            TurnOutcome::Completed
        ));
        Ok(())
    }

    #[tokio::test]
    async fn an_id_from_the_withheld_part_is_refused() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        fixture.transcript = Transcript::with_turns(20);
        let before = fixture.transcript.stored()?;
        let known = lock(&fixture.transcript.rows)[10].id().clone();
        fixture.composer.withhold_next_turn(hidden(10, 12));
        let refused = fixture.send_as(known, "Again", CancelToken::new()).await;
        assert!(refused_with(
            &refused,
            "personal message ID already exists in this transcript"
        ));
        assert!(fixture.model.compactions().is_empty());
        assert_eq!(fixture.transcript.stored()?, before);
        Ok(())
    }

    #[tokio::test]
    async fn a_summary_with_withheld_items_is_not_used() -> Result {
        let mut fixture = Fixture::new(OnSummary::Answer)?;
        let kept = Kept::default();
        kept.mount(&fixture.composer);
        fixture.send("First new message").await?;
        assert_eq!(fixture.model.compactions(), [true, false]);
        let old = kept.stored()?;
        let transcript = fixture.transcript.clone();
        let rows = Arc::new(Mutex::new(lock(&transcript.rows).clone()));

        fixture.composer.withhold_next_turn(hidden(0, 4));
        fixture.send("Second new message").await?;
        assert_eq!(fixture.model.compactions(), [true, false, true, false]);
        assert!(kept.stored()? != old);
        // The new summary fits the same selection.
        fixture.composer.withhold_next_turn(hidden(0, 4));
        fixture.send("Third new message").await?;
        assert_eq!(
            fixture.model.compactions(),
            [true, false, true, false, false]
        );
        {
            let calls = lock(&fixture.model.calls);
            assert!(calls[0].history.contains("Question number 0 "));
            assert!(!calls[2].history.contains(SUMMARY));
            assert!(calls[2].history.contains("Question number 2 "));
            assert!(calls[4].history.contains(SUMMARY));
            for call in &calls[2..] {
                for text in ["Question number 0 ", "Question number 1 "] {
                    assert!(!call.history.contains(text), "{text}");
                }
            }
        }

        // The next process does not use the kept one either.
        let mut after = Fixture::new(OnSummary::Answer)?;
        after.transcript = Transcript { rows, ..transcript };
        let kept = Kept::holding(old);
        kept.mount(&after.composer);
        after.composer.withhold_next_turn(hidden(0, 4));
        after.send("Second new message").await?;
        assert_eq!(kept.loads.load(Ordering::SeqCst), 1);
        assert_eq!(after.model.compactions(), [true, false]);
        Ok(())
    }

    #[tokio::test]
    async fn an_empty_selection_changes_no_request() -> Result {
        let rows = lock(&Transcript::with_turns(20).rows).clone();
        let id = ItemId::new();
        let mut requests = Vec::new();
        for project in [false, true] {
            let mut fixture = Fixture::new(OnSummary::Answer)?;
            fixture.transcript = Transcript {
                rows: Arc::new(Mutex::new(rows.clone())),
                live: Arc::new(AtomicBool::new(true)),
            };
            if project {
                fixture.composer = fixture.composer.for_project();
                fixture.composer.withhold_next_turn(Vec::new());
            }
            fixture
                .send_as(id.clone(), "First new message", CancelToken::new())
                .await?;
            let calls = lock(&fixture.model.calls);
            requests.push(
                calls
                    .iter()
                    .map(|call| call.history.clone())
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(requests[0].len(), 1);
        assert_eq!(requests[0], requests[1]);
        Ok(())
    }
}
