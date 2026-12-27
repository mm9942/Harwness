use std::{
    collections::BTreeSet,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use harw_core::{
    CoreError, CoreResult, ModelError, TurnOutcome,
    cancel::CancelToken,
    turn_loop::{PersonalTurnContext, PersonalTurnPurpose},
};
use harw_local_host::{
    build_personal_uia_composer,
    personal_uia::{
        PersonalForegroundDisclosure, PersonalForegroundMessage, PersonalForegroundOutcome,
        compose_personal_turn,
    },
};
use harw_protocol::{
    Cursor, PortError,
    uia::{
        AssistantAttachmentRef, AssistantAttachmentRefusal, AssistantInstanceKey,
        AssistantInstanceRef, AssistantProviderError, AssistantThreadId,
    },
};
use harw_runtime::{
    ModelSource, PersonalFileAuthority, PersonalMessageFiles, PersonalUiaComposer, SecretResolver,
    personal_tools::PersonalToolAuthority,
};
use harw_session_host::{
    AssistantAdmission, AssistantAttachmentRefused, AssistantAttachmentStore,
    AssistantSubmitHorizon, AssistantTurnFiles, HostConnection, HostError,
    canonical_persistent_uia_user_message_id,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord, ThreadKey},
};
use harw_types::{ContentDigest, ItemId, SessionId, ThreadId};
use tokio::sync::Mutex;

use super::live::{self, TurnEnd};
use crate::{
    personal_uia_chat_settings::{
        PersonalTurnUsage, TurnBudget, TurnDefaults, reserve_turn, turn_defaults_at,
    },
    personal_uia_chat_tools::{ChatTools, used},
    personal_uia_intents::{discusses, takes_back},
    personal_uia_memory::RecallDirectory,
    personal_uia_project::{ProjectConversation, ProjectTools, ProjectTurn},
    personal_uia_recall::ProcessorRoutePolicy,
};

const HISTORY_BYTES: NonZeroU64 = NonZeroU64::new(64 * 1024 * 1024).unwrap();

// Capture the fixture's optional observer only while mounting this server.
// WebSocket upgrades run in new tasks and cannot inherit an outer HTTP scope.
#[cfg(test)]
type DispatchSlot = Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

#[cfg(test)]
tokio::task_local! {
    static TEST_DISPATCH: DispatchSlot;
}

#[cfg(test)]
impl super::MountedServices {
    pub(in crate::session_serve_remote) async fn with_test_dispatch<F: std::future::Future>(
        slot: DispatchSlot,
        mount: F,
    ) -> F::Output {
        TEST_DISPATCH.scope(slot, mount).await
    }
}

/// Which conversation of the assistant a submission is for.
pub(super) enum ConversationKind {
    Canonical,
    Thread,
    /// In a project with its own memory. It has only the facts of that project
    /// and what the owner released for it.
    Project(Arc<ProjectConversation>),
}

pub(super) struct Submission {
    pub(super) enrichment: Option<Arc<dyn super::enrichment::Host>>,
    #[cfg(test)]
    dispatch: Option<DispatchSlot>,
    composer: Mutex<PersonalUiaComposer>,
    pub(super) catalog: Arc<PersonalUiaCatalog>,
    pub(super) record: PersonalUiaRecord,
    pub(super) recall_directory: RecallDirectory,
    pub(super) processor: Arc<ProcessorRoutePolicy>,
    pub(super) dod_watch: Option<harw_runtime::dod_watch::DodOwnerHandle>,
    follow: Option<super::follow::RouteGuard>,
    /// Pinned at the mount, so a switched profile changes no limit and no
    /// restriction of this conversation.
    remote_dir: PathBuf,
    /// Files of the mounted conversation. `None` accepts none.
    files: Option<Arc<AssistantAttachmentStore>>,
    image_input: Option<bool>,
    /// The confirmed destination of the composer, which a thread must share.
    processor_route: Option<String>,
    pub(super) kind: ConversationKind,
    /// The named conversation. `None` for the canonical one and for a project.
    /// Message IDs repeat between conversations, so everything that is stored
    /// about a message also needs this. A named conversation has the tools and
    /// follow-ups of the canonical one, a project has tools for its own memory
    /// only and teaches nothing.
    pub(super) thread: Option<AssistantThreadId>,
}

impl Submission {
    /// The same assistant for one named thread. Only the transcript differs, and
    /// the destination must be the confirmed one. The record stays the
    /// canonical one. The session must be the one of exactly this thread.
    pub(super) fn for_thread(
        &self,
        instance: &AssistantInstanceRef,
        thread: &AssistantThreadId,
        session: &SessionId,
    ) -> Result<Self, String> {
        let own = ThreadKey::of(&self.record, &ThreadId::from_str(thread.as_str()))
            .is_ok_and(|key| key.session() == *session);
        if !own || thread.project_part().is_some() {
            return Err("Personal UIA thread is unavailable".into());
        }
        let kind = ConversationKind::Thread;
        self.derived(instance, session, kind, Some(thread.clone()))
    }

    /// The same assistant for its conversation in a project with its own memory.
    /// Without a usable memory or a confirmed destination there is none.
    pub(super) fn for_project(
        &self,
        instance: &AssistantInstanceRef,
        project: Arc<ProjectConversation>,
    ) -> Result<Self, String> {
        if project.context.is_none() || self.processor_route.is_none() {
            return Err("Personal UIA project conversation is unavailable".into());
        }
        let session = project.session.clone();
        self.derived(instance, &session, ConversationKind::Project(project), None)
    }

    fn derived(
        &self,
        instance: &AssistantInstanceRef,
        session: &SessionId,
        kind: ConversationKind,
        thread: Option<AssistantThreadId>,
    ) -> Result<Self, String> {
        const UNAVAILABLE: &str = "Personal UIA thread is unavailable";
        if session == &self.record.canonical_session || !self.record.may_name_session(session) {
            return Err(UNAVAILABLE.into());
        }
        let route = self.record.model_route.as_ref().ok_or(UNAVAILABLE)?;
        let config = self.processor.load().map_err(|_| UNAVAILABLE)?;
        let spec = self.processor.spec().clone();
        let resolver = crate::secret_store::open_personal_uia_secret_resolver(
            &spec.home,
            &config,
            &route.provider,
        )?
        .map(|resolver| Arc::new(resolver) as Arc<dyn SecretResolver + Send + Sync>);
        let bound = PersonalUiaRecord {
            canonical_session: session.clone(),
            ..self.record.clone()
        };
        let composer =
            build_personal_uia_composer(instance, &bound, spec, ModelSource::Configured, resolver)
                .map_err(|error| error.to_string())?;
        if composer.recall_processor_route() != self.processor_route.as_deref()
            || self
                .follow
                .as_ref()
                .is_some_and(|guard| !guard.matches(&self.record, &config))
        {
            return Err(UNAVAILABLE.into());
        }
        let composer = match &kind {
            // Every turn then has to say which part of the history it may see.
            ConversationKind::Project(_) => composer.for_project(),
            ConversationKind::Canonical | ConversationKind::Thread => composer,
        };
        let image_input = composer.image_input();
        Ok(Self {
            enrichment: self.enrichment.clone(),
            #[cfg(test)]
            dispatch: self.dispatch.clone(),
            composer: Mutex::new(composer),
            catalog: Arc::clone(&self.catalog),
            record: self.record.clone(),
            recall_directory: self.recall_directory.clone(),
            processor: Arc::clone(&self.processor),
            dod_watch: self.dod_watch.clone(),
            follow: self.follow.clone(),
            remote_dir: self.remote_dir.clone(),
            files: None,
            image_input,
            processor_route: self.processor_route.clone(),
            kind,
            thread,
        })
    }

    /// Whether this submission was made for exactly this conversation with the
    /// same rights. A project of which anything changed needs a new one, because
    /// the composer keeps a summary of what it has seen.
    pub(super) fn serves(&self, project: Option<&ProjectConversation>) -> bool {
        match (&self.kind, project) {
            (ConversationKind::Canonical | ConversationKind::Thread, None) => true,
            (ConversationKind::Project(own), Some(project)) => same_rights(own, project),
            _ => false,
        }
    }

    pub(super) fn ready(&self, revision: NonZeroU64) -> bool {
        self.record.is_active()
            && self.record.config_revision == revision
            && self
                .follow
                .as_ref()
                .is_none_or(|guard| guard.current(&self.record))
    }

    pub(super) fn current(&self, record: &PersonalUiaRecord) -> bool {
        &self.record == record && self.ready(record.config_revision)
    }

    pub(super) fn still_mounted(&self) -> bool {
        self.ready(self.record.config_revision)
            && self
                .catalog
                .read(&self.record.instance)
                .is_ok_and(|record| record.as_ref() == Some(&self.record))
    }

    /// Whether the owner's policy lets a message teach a preference.
    fn captures_memory(&self) -> bool {
        crate::personal_uia_policy::current(&self.catalog, &self.record).captures_memory()
    }

    /// The stored choices for a message. An unreadable file refuses the turn,
    /// because it may have held a restriction.
    pub(super) async fn turn_defaults(&self) -> Result<TurnDefaults, PortError> {
        let (remote, record) = (self.remote_dir.clone(), self.record.clone());
        tokio::task::spawn_blocking(move || turn_defaults_at(&remote, &record))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| PortError::Denied("personal UIA chat settings unavailable".into()))
    }

    /// Which tools a stored reply used is only shown later. Without the row
    /// the reply stays as it is.
    async fn record_tools(&self, tools: &ChatTools, reply: &ItemId) {
        let used = tools.used();
        if used.is_empty() {
            return;
        }
        let (remote, record, reply) = (self.remote_dir.clone(), self.record.clone(), reply.clone());
        let stored =
            tokio::task::spawn_blocking(move || used::record(&remote, &record, &reply, &used))
                .await;
        if !matches!(stored, Ok(Ok(()))) {
            tracing::warn!("personal_uia.used_tools_not_recorded");
        }
    }

    pub(super) fn destination_current(&self) -> bool {
        self.follow.as_ref().is_none_or(|guard| {
            self.processor
                .load()
                .is_ok_and(|config| guard.matches(&self.record, &config))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open(
        home: &Path,
        profile: &Path,
        config: &harw_config::ResolvedConfig,
        catalog: Arc<PersonalUiaCatalog>,
        instance: &AssistantInstanceRef,
        record: &PersonalUiaRecord,
        recall_directory: RecallDirectory,
        follow: Option<super::follow::RouteGuard>,
        dod_watch: Option<harw_runtime::dod_watch::DodOwnerHandle>,
    ) -> Result<Option<Self>, String> {
        if !record.is_active() || record.profile_policy.is_some() != follow.is_some() {
            return Err("Personal UIA profile binding is unavailable".into());
        }
        let Some(route) = &record.model_route else {
            return Ok(None);
        };
        let resolver =
            crate::secret_store::open_personal_uia_secret_resolver(home, config, &route.provider)?
                .map(|resolver| Arc::new(resolver) as Arc<dyn SecretResolver + Send + Sync>);
        let processor = Arc::new(
            ProcessorRoutePolicy::new(home, profile)
                .map_err(|_| "Personal UIA processor profile is unavailable")?,
        );
        let composer = build_personal_uia_composer(
            instance,
            record,
            processor.spec().clone(),
            ModelSource::Configured,
            resolver,
        )
        .map_err(|error| error.to_string())?;
        if follow.is_some() {
            let approved = harw_runtime::personal_recall::processor_route_for_config(
                config,
                &route.provider,
                &route.model,
                record.config_revision,
            )
            .map_err(|_| "Personal UIA profile destination is unavailable")?;
            if composer.recall_processor_route() != Some(approved.as_str()) {
                return Err("Personal UIA profile destination changed during setup".into());
            }
        }
        let image_input = composer.image_input();
        let processor_route = composer.recall_processor_route().map(str::to_owned);
        Ok(Some(Self {
            enrichment: None,
            #[cfg(test)]
            dispatch: TEST_DISPATCH.try_with(Arc::clone).ok(),
            composer: Mutex::new(composer),
            catalog,
            record: record.clone(),
            recall_directory,
            processor,
            dod_watch,
            follow,
            remote_dir: profile
                .join(crate::session_serve::STATE_DIR_NAME)
                .join(crate::session_serve_remote::REMOTE_DIR_NAME),
            files: None,
            image_input,
            processor_route,
            kind: ConversationKind::Canonical,
            thread: None,
        }))
    }

    /// Install only a trusted on-mount adapter. A missing adapter leaves this
    /// instance and all derived conversations on the existing message path.
    pub(super) fn with_enrichment(mut self, host: Arc<dyn super::enrichment::Host>) -> Self {
        self.enrichment = Some(host);
        self
    }

    /// The store belongs to the mount and outlives a change of the model.
    pub(super) fn with_files(mut self, files: Option<Arc<AssistantAttachmentStore>>) -> Self {
        self.files = files;
        self
    }

    /// Whether the selected model takes images. `None` is unknown.
    pub(super) const fn image_input(&self) -> Option<bool> {
        self.image_input
    }

    /// Answer early, before a message waits in the queue. This changes nothing,
    /// and [`Self::open_files`] decides again with the model of that time.
    pub(super) async fn check_files(
        &self,
        connection: &Arc<HostConnection>,
        refs: &[AssistantAttachmentRef],
    ) -> Result<Result<(), AssistantAttachmentRefused>, PortError> {
        match &self.files {
            Some(store) => store.check(connection, refs, self.image_input).await,
            None if refs.is_empty() => Ok(Ok(())),
            None => Ok(Err(NO_FILES)),
        }
    }

    /// Check and load the new files of one message, and make the files of the
    /// conversation available to its turn.
    pub(super) async fn open_files(
        &self,
        connection: &Arc<HostConnection>,
        admission: &AssistantAdmission,
        request_id: &str,
        refs: &[AssistantAttachmentRef],
    ) -> Result<Result<Option<Arc<AssistantTurnFiles>>, AssistantAttachmentRefused>, PortError>
    {
        let Some(store) = &self.files else {
            return Ok(if refs.is_empty() {
                Ok(None)
            } else {
                Err(NO_FILES)
            });
        };
        let item = ItemId::try_from_str(request_id)
            .ok()
            .and_then(|id| {
                canonical_persistent_uia_user_message_id(
                    &admission.instance().key,
                    connection.identity(),
                    &id,
                )
                .ok()
            })
            .ok_or_else(|| PortError::Protocol("invalid personal UIA message ID".into()))?;
        let opened = store
            .open_turn(connection, admission, item, refs, self.image_input)
            .await?;
        Ok(opened.map(|files| Some(Arc::new(files))))
    }
}

/// The same part with the same decisions of the owner about it.
fn same_rights(one: &ProjectConversation, other: &ProjectConversation) -> bool {
    fn sources(project: &ProjectConversation) -> Option<(Option<u64>, BTreeSet<Release<'_>>)> {
        let memory = &project.context.as_ref()?.memory;
        let sources = memory.reads().sources.iter();
        Some((
            memory.policy_revision(),
            sources
                .map(|source| (source.project.as_str(), source.part.as_str(), source.epoch))
                .collect(),
        ))
    }
    one.part_id == other.part_id
        && one.session == other.session
        && sources(one).is_some_and(|own| sources(other) == Some(own))
}

/// Project, part and number of one release.
type Release<'a> = (&'a str, &'a str, u64);

const NO_FILES: AssistantAttachmentRefused = AssistantAttachmentRefused {
    attachment: None,
    reason: AssistantAttachmentRefusal::Unavailable,
};

/// The files of one turn for its model calls. The turn itself owns them, so a
/// dropped turn leaves nothing in the composer.
struct TurnFiles(Weak<AssistantTurnFiles>);

impl PersonalFileAuthority for TurnFiles {
    fn files(&self, messages: &[ItemId]) -> Vec<PersonalMessageFiles> {
        self.0
            .upgrade()
            .map(|files| files.files(messages))
            .unwrap_or_default()
            .into_iter()
            .map(|files| PersonalMessageFiles {
                images: files.images,
                context: files.context,
            })
            .collect()
    }
}

/// One message with the choices of its submit version.
pub(super) struct Message {
    pub(super) request_id: String,
    pub(super) text: String,
    pub(super) config_revision: NonZeroU64,
    pub(super) purpose: PersonalTurnPurpose,
    /// What the owner asked of this reply. A restriction also means that it
    /// teaches nothing and starts no follow-up.
    pub(super) context: PersonalTurnContext,
}

impl Submission {
    /// Compose the one running turn of this conversation. The caller has
    /// admitted the sender. After an error the outcome is uncertain, so the
    /// message must never be submitted again.
    pub(super) async fn compose(
        &self,
        connection: Arc<HostConnection>,
        admission: AssistantAdmission,
        horizon: AssistantSubmitHorizon,
        turn: live::Turn,
        message: Message,
        cancel: CancelToken,
    ) -> Result<TurnEnd, PortError> {
        let files = self
            .open_files(&connection, &admission, &message.request_id, &[])
            .await?
            .map_err(|_| PortError::Denied("personal files unavailable".into()))?;
        Box::pin(self.compose_with_files(
            connection, admission, horizon, turn, message, files, None, cancel,
        ))
        .await
    }

    /// Like [`Self::compose`], with the opened files of this same message.
    /// `project` is the conversation of a project as it was resolved for this
    /// message, and never the one from the time this submission was made.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn compose_with_files(
        &self,
        connection: Arc<HostConnection>,
        admission: AssistantAdmission,
        horizon: AssistantSubmitHorizon,
        turn: live::Turn,
        message: Message,
        files: Option<Arc<AssistantTurnFiles>>,
        project: Option<Arc<ProjectConversation>>,
        cancel: CancelToken,
    ) -> Result<TurnEnd, PortError> {
        if !self.serves(project.as_deref()) {
            return Err(PortError::Revoked);
        }
        // `turn` stays a parameter: an early return releases the composer
        // before the next message can start.
        let Message {
            request_id,
            text,
            config_revision,
            purpose,
            context,
        } = message;
        let unrestricted = context.restriction().is_none();
        let learn = unrestricted && !matches!(self.kind, ConversationKind::Project(_));
        // These read the general memory by name, which a project may not see.
        if project.is_some() && live::names_recall(&text) {
            let end = self.refused_in_project(NOT_HERE).await;
            turn.finish(end.clone());
            return Ok(end);
        }
        if self.follow.is_some() && !self.ready(config_revision) {
            let end = if cancel.is_cancelled() {
                TurnEnd::Stopped { user_message: None }
            } else {
                TurnEnd::RefreshRequired
            };
            turn.finish(end.clone());
            return Ok(end);
        }
        let horizon = if let Some(guard) = self.follow.clone() {
            horizon.restrict(move || guard.inputs_current())
        } else {
            horizon
        };
        let horizon = match project.clone() {
            Some(conversation) => horizon.restrict(move || conversation.recheck().is_ok()),
            None => horizon,
        };
        let expected_head = connection
            .resolve_persistent_uia_submit_horizon(&horizon)
            .await?;
        let mut composer = self
            .composer
            .try_lock()
            .map_err(|_| PortError::Busy("personal UIA already composing".into()))?;
        let binding = composer.binding();
        if binding.instance != *admission.instance() || binding.config_revision != config_revision {
            return Err(PortError::Revoked);
        }
        let project = match project {
            Some(conversation) => {
                let opened = self.open_project(conversation, expected_head, unrestricted);
                let Some(opened) = opened.await else {
                    let end = self.refused_in_project(NOT_NOW).await;
                    drop(composer);
                    turn.finish(end.clone());
                    return Ok(end);
                };
                // Also with nothing to hide: the composer refuses a turn of a
                // project that does not say so.
                composer.withhold_next_turn(opened.withheld().to_vec());
                Some(opened)
            }
            None => None,
        };
        let message = PersonalForegroundMessage {
            expected_head,
            purpose,
            client_message_id: ItemId::try_from_str(request_id)
                .map_err(|_| PortError::Protocol("invalid personal UIA message ID".into()))?,
            text,
        };
        let taken_back = project.is_none() && takes_back(&message.text);
        let discussed = project.is_none() && discusses(&message.text);
        let budget_id = canonical_persistent_uia_user_message_id(
            &admission.instance().key,
            connection.identity(),
            &message.client_message_id,
        )
        .map_err(|_| PortError::Protocol("invalid personal UIA message ID".into()))?;
        // Capture the restriction before the composer consumes the context.
        let can_enrich = self.enrichment.is_some() && learn && !taken_back && !discussed
            && context.purposes().len() == 1;
        // An unreadable policy captures nothing, and the turn goes on.
        let preference = (learn && self.captures_memory())
            .then(|| {
                crate::personal_uia_persona::learning::Signal::parse(
                    &message.text,
                    &message.client_message_id,
                    self.thread.as_ref(),
                )
            })
            .flatten();
        let recall = crate::personal_uia_recall::for_message(
            &self.recall_directory,
            &self.record,
            &composer,
            &connection,
            &admission,
            &message,
        )?;
        let persona = crate::personal_uia_recall::for_persona(
            &self.recall_directory,
            &self.record,
            &composer,
            &connection,
            &admission,
            &message,
        )?;
        let directory = self.recall_directory.clone();
        let record = self.record.clone();
        let snapshot = tokio::task::spawn_blocking(move || directory.current_persona(&record).ok())
            .await
            .ok()
            .flatten();
        // An unreadable Persona leaves an ordinary turn neutral and nameless,
        // because the owner may have changed the name. Replace the name on
        // every submission so that no earlier one remains.
        let name = snapshot
            .as_ref()
            .and_then(|snapshot| composer.display_name(&snapshot.fields))
            .map(str::to_owned);
        composer.name_next_turn(name.as_deref());
        composer.guide_next_turn(Some(context));
        let turn_persona = snapshot.and_then(|snapshot| {
            crate::personal_uia_recall::TurnPersona::read(&composer, message.purpose, snapshot)
        });
        let standing = crate::personal_uia_recall::for_standing(
            &self.recall_directory,
            &self.record,
            &composer,
            &connection,
            &admission,
            &message,
        );
        let sections = super::turn::prepare(
            self,
            &composer,
            &connection,
            &admission,
            &message,
            project.as_ref(),
        );
        // A correction is itself restricted, but it still ends the open proposal
        // that it answers.
        let follow_ups = if learn || taken_back {
            super::turn::listen(self, &message)
        } else {
            Vec::new()
        };
        // End all borrows of the non-Sync composer before blocking I/O.
        let recall = match recall {
            Some(input) => {
                let processor = Arc::clone(&self.processor);
                Some(
                    tokio::task::spawn_blocking(move || input.open(processor))
                        .await
                        .map_err(|_| PortError::Denied("personal recall unavailable".into()))??,
                )
            }
            None => None,
        };
        // Only an explicit directive requires the Persona. Without one, a
        // missing standing approval leaves the turn neutral.
        let directed = persona.is_some();
        let persona = match turn_persona {
            Some(current) => {
                let processor = Arc::clone(&self.processor);
                tokio::task::spawn_blocking(move || {
                    crate::personal_uia_recall::approved_persona(
                        persona, standing, current, processor,
                    )
                })
                .await
                .ok()
                .flatten()
            }
            None => None,
        };
        if directed && persona.is_none() {
            return Err(PortError::Denied(
                "personal persona disclosure unavailable".into(),
            ));
        }
        let data = super::turn::open(sections).await?;
        // A restricted message gets no tools. Without the processor route no
        // answer could be shown later, so nothing is offered then.
        let tool_selection = if learn && composer.recall_processor_route().is_some() {
            let home = self.processor.spec().home.clone();
            let (admission, record) = (admission.clone(), self.record.clone());
            let id = budget_id.clone();
            let digest = ContentDigest::of(message.text.as_bytes());
            let thread = self.thread.clone();
            tokio::task::spawn_blocking(move || {
                crate::personal_uia_chat_tools::for_turn(
                    &home,
                    &admission,
                    &record,
                    thread.as_ref(),
                    &id,
                    digest,
                )
            })
            .await
            .ok()
        } else {
            None
        };
        let selection_returned = tool_selection.is_some();
        let tools = tool_selection.flatten();
        if discussed {
            // Without tools nothing else ends an action that this conversation
            // prepared before. A failure needs no answer: the action still
            // needs its code and expires after ten minutes.
            let home = self.processor.spec().home.clone();
            let (admission, record) = (admission.clone(), self.record.clone());
            let (thread, id) = (self.thread.clone(), budget_id.clone());
            let _ = tokio::task::spawn_blocking(move || {
                crate::personal_uia_chat_tools::drop_prepared(
                    &home,
                    &admission,
                    &record,
                    thread.as_ref(),
                    &id,
                );
            })
            .await;
        }
        // Apart from `tools`, whose use is recorded for the canonical and the
        // named conversations.
        let project_tools = project
            .filter(|_| unrestricted && composer.recall_processor_route().is_some())
            .map(|project| {
                Arc::new(ProjectTools::new(
                    project,
                    self.processor.spec().home.clone(),
                    Arc::clone(&self.catalog),
                    self.record.clone(),
                )) as Arc<dyn PersonalToolAuthority>
            });
        composer.tools_next_turn(
            tools
                .clone()
                .map(|tools| tools as Arc<dyn PersonalToolAuthority>)
                .or(project_tools),
        );
        composer.files_next_turn(files.as_ref().map(|files| {
            Arc::new(TurnFiles(Arc::downgrade(files))) as Arc<dyn PersonalFileAuthority>
        }));
        // From here on a dropped turn leaves its files bound. A later look
        // into the transcript decides about them.
        if let Some(files) = &files
            && files.bind().await.is_err()
        {
            drop(composer);
            turn.finish(TurnEnd::RefreshRequired);
            return Ok(TurnEnd::RefreshRequired);
        }
        // The limits decide only here. An admitted reply runs to its end. A
        // stop or a refusal until now sent and stored nothing.
        let _ = composer.take_meter();
        let token_bound = composer.turn_token_bound();
        let budget = match admit(
            &self.remote_dir,
            &self.processor.spec().home,
            &self.record.instance,
            budget_id.as_str(),
            token_bound,
            &cancel,
        )
        .await
        {
            Ok(budget) => budget,
            Err(end) => {
                if let Some(files) = &files {
                    files.release().await;
                }
                drop(composer);
                turn.finish(end.clone());
                return Ok(end);
            }
        };
        // No model call or search before foreground admission and tool selection.
        // The existing Context owner gets a single nonwaiting read at final fit.
        let enrichment_lease = if can_enrich && selection_returned && tools.is_none()
            && super::enrichment::has_capacity(&data)
        {
            super::enrichment::begin(
                self, &composer, &connection, &admission, &budget_id, &message, &cancel, files.is_some(),
            )
        } else {
            None
        };
        // Noted before the send, so a stop before the receipt loses nothing.
        if let Some(preference) = &preference {
            preference
                .announce(
                    self.processor.spec().home.clone(),
                    admission.clone(),
                    config_revision,
                    budget_id.clone(),
                )
                .await;
        }
        let started = Instant::now();
        composer.stream_next_turn(Some(turn.opener()));
        // The user's message is durable before the model call. A stop keeps
        // it in the transcript and only leaves out the reply.
        //
        // Keep the full turn loop out of the nested task-local admission
        // futures. Poll it on this task so every dispatch check still runs.
        let reply = Box::pin(compose_personal_turn(
            &mut composer,
            Arc::clone(&connection),
            horizon,
            message,
            HISTORY_BYTES,
            cancel.clone(),
            PersonalForegroundDisclosure {
                recall,
                persona,
                data,
            },
        ));
        #[cfg(test)]
        let reply = async {
            let probe = self
                .dispatch
                .as_ref()
                .and_then(|slot| slot.lock().ok()?.take());
            if let Some(probe) = probe {
                harw_provider_http::ExactRequestAdmission::with_scope(
                    move || {
                        probe();
                        true // Only the inner production checks can refuse the send.
                    },
                    reply,
                )
                .await
            } else {
                reply.await
            }
        };
        let outcome = if let Some(guard) = self.follow.clone() {
            let processor = Arc::clone(&self.processor);
            let record = self.record.clone();
            harw_provider_http::ExactRequestAdmission::with_scope(
                move || {
                    processor
                        .load()
                        .is_ok_and(|config| guard.matches(&record, &config))
                },
                reply,
            )
            .await
        } else {
            reply.await
        };
        drop(enrichment_lease);
        // Settle before any check below can return early. No borrow of the
        // non-Sync composer may reach the await.
        let meter = composer.take_meter();
        account(budget, meter.model_calls, meter.tokens, started.elapsed()).await;
        if let Some(files) = &files {
            let (stored, refused) = file_outcome(&outcome);
            files.settle(stored, refused).await;
        }
        let catalog = Arc::clone(&self.catalog);
        let instance = admission.instance().clone();
        let current = tokio::task::spawn_blocking(move || catalog.read_for_coordinator(&instance))
            .await
            .map_err(|_| {
                PortError::Transport("personal UIA config could not be verified".into())
            })??;
        if current.as_ref() != Some(&self.record) {
            return Err(PortError::Revoked);
        }
        connection.revalidate_persistent_uia(&admission).await?;
        let end = match outcome {
            // A stored reply that is withheld here, or stored without its
            // receipt, must not confirm a stop. The client reloads the history.
            PersonalForegroundOutcome::Completed(receipt) if self.ready(config_revision) => {
                TurnEnd::Committed {
                    user_message: receipt.user_message,
                    assistant_message: receipt.assistant_message,
                }
            }
            PersonalForegroundOutcome::Completed(_) | PersonalForegroundOutcome::Uncertain(_) => {
                TurnEnd::RefreshRequired
            }
            PersonalForegroundOutcome::Unanswered { user_message, end } => unanswered(
                self.record
                    .model_route
                    .as_ref()
                    .map(|route| route.provider.as_str()),
                user_message,
                end,
                cancel.is_cancelled(),
            ),
        };
        drop(composer);
        // From here on readers see the end and the next message can start.
        turn.finish(end.clone());
        if let (
            Some(tools),
            TurnEnd::Committed {
                assistant_message, ..
            },
        ) = (tools, &end)
        {
            self.record_tools(&tools, assistant_message).await;
        }
        if let TurnEnd::Committed {
            user_message,
            assistant_message,
        } = &end
            && (preference.is_some() || !follow_ups.is_empty())
        {
            // The measurement always adds one follow-up and needs no closing check.
            let closing = preference.is_some() || follow_ups.len() > 1;
            let committed = super::turn::Committed {
                home: self.processor.spec().home.clone(),
                admission: admission.clone(),
                config_revision,
                user_message: user_message.clone(),
                assistant_message: assistant_message.clone(),
            };
            if let Some(preference) = preference {
                preference
                    .after_commit(
                        committed.home.clone(),
                        committed.admission.clone(),
                        committed.config_revision,
                        committed.user_message.clone(),
                        committed.assistant_message.clone(),
                        expected_head.durable,
                    )
                    .await;
            }
            super::turn::after_commit(follow_ups, committed).await;
            if closing {
                connection.revalidate_persistent_uia(&admission).await?;
            }
        }
        Ok(end)
    }
}

/// Key and English text for a turn of a project that sent nothing.
type Refusal = (&'static str, &'static str);

const NOT_HERE: Refusal = (
    "project_memory.assistant_not_here",
    "This is not available in a project with its own memory yet. Use the general conversation.",
);
const NOT_NOW: Refusal = (
    "project_memory.assistant_not_now",
    "The memory of this project cannot be used right now. Nothing was sent.",
);

impl Submission {
    /// Decide what this turn sees of its project. `None` means that the turn
    /// must not run.
    async fn open_project(
        &self,
        conversation: Arc<ProjectConversation>,
        head: Cursor,
        unrestricted: bool,
    ) -> Option<Arc<ProjectTurn>> {
        let (catalog, record) = (Arc::clone(&self.catalog), self.record.clone());
        let home = self.processor.spec().home.clone();
        let opened = tokio::task::spawn_blocking(move || -> Result<_, HostError> {
            let policy = crate::personal_uia_policy::current(&catalog, &record);
            // Unreadable is no limit here: nothing is deleted then, and nothing
            // is learned.
            let memory_days = policy
                .stored
                .as_ref()
                .and_then(|policy| policy.settings.retention.memory_days);
            let may_learn = unrestricted && policy.captures_memory();
            let turn = ProjectTurn::open(conversation, head, may_learn, memory_days)?;
            crate::personal_uia_checkpoint::drop_outdated(&home, &record, &turn);
            Ok(turn)
        })
        .await;
        let turn = opened.ok().and_then(Result::ok);
        if turn.is_none() {
            tracing::warn!("personal_uia.project_turn_unavailable");
        }
        turn
    }

    /// The certain end of a turn that sent and stored nothing.
    async fn refused_in_project(&self, (key, english): Refusal) -> TurnEnd {
        let home = self.processor.spec().home.clone();
        let text = harw_tui::i18n::tr_for(language(home).await, key, english);
        project_refusal(text)
    }
}

fn project_refusal(text: &str) -> TurnEnd {
    let provider = "harw".to_owned();
    TurnEnd::Failed {
        user_message: None,
        error: AssistantProviderError::new(provider.clone(), None, None, Some(text)).unwrap_or(
            AssistantProviderError {
                provider,
                status: None,
                retry_after_secs: None,
                message: None,
            },
        ),
    }
}

/// The language of the texts that this host itself answers with.
async fn language(home: PathBuf) -> harw_config::UiLanguage {
    tokio::task::spawn_blocking(move || crate::onboarding::setup_language(&home))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(harw_config::UiLanguage::English)
}

/// Ask the daily limits before anything is sent. `Err` is the certain end of
/// a turn which never started.
async fn admit(
    remote_dir: &Path,
    home: &Path,
    key: &AssistantInstanceKey,
    message_id: &str,
    token_bound: u64,
    cancel: &CancelToken,
) -> Result<TurnBudget, TurnEnd> {
    if cancel.is_cancelled() {
        return Err(TurnEnd::Stopped { user_message: None });
    }
    let asked = reserve_turn(remote_dir, key, message_id, token_bound).await;
    if cancel.is_cancelled() {
        if let Ok(budget) = asked {
            budget.release().await;
        }
        return Err(TurnEnd::Stopped { user_message: None });
    }
    match asked {
        Ok(budget) => Ok(budget),
        Err(refusal) => {
            let language = language(home.to_owned()).await;
            Err(TurnEnd::Failed {
                user_message: None,
                error: refusal.error(language),
            })
        }
    }
}

/// Charge what the calls of a turn used. Without any call nothing was sent.
async fn account(budget: TurnBudget, model_calls: u64, tokens: Option<u64>, elapsed: Duration) {
    if model_calls == 0 {
        budget.release().await;
    } else {
        let usage = PersonalTurnUsage {
            model_calls: Some(model_calls),
            tokens,
        };
        budget.settle(usage, elapsed).await;
    }
}

/// Whether the user message is certainly stored, and whether the provider
/// refused the request for good, so that its files must not be repeated.
fn file_outcome(outcome: &PersonalForegroundOutcome) -> (bool, bool) {
    match outcome {
        PersonalForegroundOutcome::Completed(_) => (true, false),
        PersonalForegroundOutcome::Uncertain(_) => (false, false),
        PersonalForegroundOutcome::Unanswered { user_message, end } => (
            user_message.is_some(),
            matches!(
                end,
                Err(CoreError::Model(
                    ModelError::RequestFailed(_)
                        | ModelError::ContextLength { .. }
                        | ModelError::ImageLimit { .. }
                ))
            ),
        ),
    }
}

/// Name the end of a turn that certainly stored no reply. Everything that is
/// not the provider's own answer stays inconclusive.
fn unanswered(
    provider: Option<&str>,
    user_message: Option<ItemId>,
    end: CoreResult<TurnOutcome>,
    cancelled: bool,
) -> TurnEnd {
    let (status, retry_after_secs, message) = match end {
        Ok(TurnOutcome::Cancelled { .. }) | Err(CoreError::Model(ModelError::Cancelled))
            if cancelled =>
        {
            return TurnEnd::Stopped { user_message };
        }
        Ok(TurnOutcome::Refused { detail }) => (None, None, detail),
        Ok(_) => (None, None, None),
        Err(CoreError::Model(error)) => provider_answer(error),
        Err(_) => return TurnEnd::RefreshRequired,
    };
    provider
        .and_then(|provider| {
            AssistantProviderError::new(
                provider.to_owned(),
                status,
                retry_after_secs,
                message.as_deref(),
            )
            .ok()
        })
        .map_or(TurnEnd::RefreshRequired, |error| TurnEnd::Failed {
            user_message,
            error,
        })
}

/// Status, retry time and text the provider itself gave. Credential, timeout,
/// transport and local errors keep their text on this host.
fn provider_answer(error: ModelError) -> (Option<u16>, Option<u64>, Option<String>) {
    match error {
        ModelError::RateLimited {
            retry_after_secs,
            message,
        } => (Some(429), Some(retry_after_secs), Some(message)),
        ModelError::Transient {
            status: Some(status),
            retry_after_secs,
            message,
        } => (Some(status), retry_after_secs, Some(message)),
        ModelError::QuotaExceeded { message }
        | ModelError::ContextLength { message }
        | ModelError::ImageLimit { message }
        | ModelError::RequestFailed(message) => (None, None, Some(message)),
        ModelError::Refusal { detail } => (None, None, detail),
        _ => (None, None, None),
    }
}

#[cfg(test)]
mod tests {
    use harw_core::cancel::CancelReason;
    use harw_protocol::uia::AssistantBudgetResource;

    use super::*;
    use crate::personal_uia_policy::{
        Budget,
        tests::{TestResult, instance, store_policy},
    };

    /// One assistant with a limit of 100 tokens a day.
    struct Limited {
        root: tempfile::TempDir,
        remote: PathBuf,
        record: PersonalUiaRecord,
    }

    impl Limited {
        fn new() -> TestResult<Self> {
            let (root, remote, record) = instance()?;
            store_policy(&remote, &record, |policy| {
                policy.settings.budget.tokens = Some(100);
            })?;
            Ok(Self {
                root,
                remote,
                record,
            })
        }

        async fn admit(
            &self,
            message_id: &str,
            cancel: &CancelToken,
        ) -> Result<TurnBudget, TurnEnd> {
            admit(
                &self.remote,
                self.root.path(),
                &self.record.instance,
                message_id,
                80,
                cancel,
            )
            .await
        }

        async fn admitted(&self, message_id: &str) -> TestResult<TurnBudget> {
            Ok(self
                .admit(message_id, &CancelToken::new())
                .await
                .map_err(|_| "the reply was refused")?)
        }

        /// Used and reserved tokens of the day.
        fn tokens(&self) -> TestResult<(Option<u64>, Option<u64>)> {
            let standing = Budget::open(&self.remote, &self.record.instance)?
                .standing(jiff::Timestamp::now())?
                .ok_or("no budget")?;
            let row = standing
                .rows
                .iter()
                .find(|row| row.resource == AssistantBudgetResource::Tokens)
                .ok_or("no token row")?;
            Ok((row.used, row.reserved))
        }
    }

    #[tokio::test]
    async fn a_reply_is_settled_and_a_spent_limit_refuses_the_next_one() -> TestResult {
        let limited = Limited::new()?;
        let elapsed = Duration::from_millis(1);
        let first = limited.admitted("one").await?;
        assert_eq!(limited.tokens()?, (Some(0), Some(80)));
        account(first, 1, Some(40), elapsed).await;
        assert_eq!(limited.tokens()?, (Some(40), Some(0)));
        account(limited.admitted("two").await?, 2, Some(60), elapsed).await;

        let Err(TurnEnd::Failed {
            user_message: None,
            error,
        }) = limited.admit("three", &CancelToken::new()).await
        else {
            return Err("the reply was not refused".into());
        };
        assert_eq!(error.provider, "harw");
        assert!(error.message.is_some() && error.retry_after_secs.is_some());
        assert_eq!(limited.tokens()?, (Some(100), Some(0)));
        Ok(())
    }

    #[tokio::test]
    async fn a_reply_without_a_call_is_released_and_unknown_use_stays_unknown() -> TestResult {
        let limited = Limited::new()?;
        account(limited.admitted("one").await?, 0, Some(0), Duration::ZERO).await;
        assert_eq!(limited.tokens()?, (Some(0), Some(0)));
        account(limited.admitted("two").await?, 1, None, Duration::ZERO).await;
        assert_eq!(limited.tokens()?, (None, Some(0)));
        Ok(())
    }

    #[tokio::test]
    async fn a_stop_before_the_first_call_holds_no_budget() -> TestResult {
        let limited = Limited::new()?;
        let cancel = CancelToken::new();
        let (stopped, ()) = tokio::join!(limited.admit("one", &cancel), async {
            cancel.cancel(CancelReason::User);
        });
        assert!(matches!(
            stopped,
            Err(TurnEnd::Stopped { user_message: None })
        ));
        assert_eq!(limited.tokens()?, (Some(0), Some(0)));

        // A stop which came first asks no limit and creates no ledger.
        let limited = Limited::new()?;
        assert!(matches!(
            limited.admit("one", &cancel).await,
            Err(TurnEnd::Stopped { user_message: None })
        ));
        assert_eq!(limited.tokens()?, (None, None));
        Ok(())
    }

    #[test]
    fn only_a_final_refusal_withholds_files_and_only_a_known_message_keeps_them() {
        let unanswered = |user: Option<&str>, error| PersonalForegroundOutcome::Unanswered {
            user_message: user.map(ItemId::from_str),
            end: Err(CoreError::Model(error)),
        };
        let text = || "too many images".to_owned();
        for (outcome, expected) in [
            (
                unanswered(Some("user-1"), ModelError::RequestFailed(text())),
                (true, true),
            ),
            (
                unanswered(
                    Some("user-1"),
                    ModelError::ContextLength { message: text() },
                ),
                (true, true),
            ),
            (
                unanswered(Some("user-1"), ModelError::ImageLimit { message: text() }),
                (true, true),
            ),
            (
                unanswered(None, ModelError::ImageLimit { message: text() }),
                (false, true),
            ),
            (
                unanswered(Some("user-1"), ModelError::Timeout { message: text() }),
                (true, false),
            ),
            (unanswered(None, ModelError::Cancelled), (false, false)),
            (
                PersonalForegroundOutcome::Uncertain(CoreError::TurnRejected("fixture".into())),
                (false, false),
            ),
        ] {
            assert_eq!(file_outcome(&outcome), expected);
        }
    }

    fn failed(error: ModelError) -> Option<AssistantProviderError> {
        match unanswered(
            Some("fixture"),
            Some(ItemId::from_str("user-1")),
            Err(CoreError::Model(error)),
            false,
        ) {
            TurnEnd::Failed {
                user_message: Some(_),
                error,
            } => Some(error),
            _ => None,
        }
    }

    #[test]
    fn a_provider_answer_is_named_without_private_text() {
        let text = || "limit reached".to_owned();
        let limited = failed(ModelError::RateLimited {
            retry_after_secs: 0,
            message: text(),
        });
        assert!(limited.is_some_and(|error| {
            error.provider == "fixture"
                && error.status == Some(429)
                && error.retry_after_secs == Some(0)
                && error.message.as_deref() == Some("limit reached")
        }));
        let images = failed(ModelError::ImageLimit { message: text() });
        assert!(images.is_some_and(|error| {
            error.provider == "fixture"
                && error.status.is_none()
                && error.retry_after_secs.is_none()
                && error.message.as_deref() == Some("limit reached")
        }));
        let overloaded = failed(ModelError::Transient {
            status: Some(529),
            retry_after_secs: None,
            message: text(),
        });
        assert!(overloaded.is_some_and(|error| {
            error.status == Some(529) && error.retry_after_secs.is_none() && error.message.is_some()
        }));
        for private in [
            ModelError::Auth { message: text() },
            ModelError::Timeout { message: text() },
            ModelError::Truncated { message: text() },
            ModelError::Transient {
                status: None,
                retry_after_secs: None,
                message: text(),
            },
            ModelError::EmptyResponse,
        ] {
            assert!(failed(private).is_some_and(|error| {
                error.status.is_none()
                    && error.retry_after_secs.is_none()
                    && error.message.is_none()
            }));
        }
    }

    #[test]
    fn only_a_requested_stop_is_confirmed_and_other_errors_stay_uncertain() {
        let stop = || {
            Ok(TurnOutcome::Cancelled {
                reason: CancelReason::User,
            })
        };
        let model = || Err(CoreError::Model(ModelError::Cancelled));
        for end in [stop(), model()] {
            assert!(matches!(
                unanswered(Some("fixture"), None, end, true),
                TurnEnd::Stopped { user_message: None }
            ));
        }
        for end in [stop(), model(), Ok(TurnOutcome::Truncated)] {
            assert!(matches!(
                unanswered(Some("fixture"), None, end, false),
                TurnEnd::Failed { .. }
            ));
        }
        for cancelled in [false, true] {
            let local = Err(CoreError::TurnRejected("fixture".into()));
            assert!(matches!(
                unanswered(Some("fixture"), None, local, cancelled),
                TurnEnd::RefreshRequired
            ));
        }
        assert!(matches!(
            unanswered(None, None, Ok(TurnOutcome::Truncated), false),
            TurnEnd::RefreshRequired
        ));
    }

    #[test]
    fn a_refused_project_turn_tells_its_reason_in_every_language() {
        for (key, english) in [NOT_HERE, NOT_NOW] {
            for language in [
                harw_config::UiLanguage::English,
                harw_config::UiLanguage::German,
                harw_config::UiLanguage::Spanish,
                harw_config::UiLanguage::French,
            ] {
                let text = harw_tui::i18n::tr_for(language, key, english);
                assert!(matches!(
                    project_refusal(text),
                    TurnEnd::Failed { user_message: None, error }
                        if error.message.as_deref() == Some(text)
                ));
            }
        }
    }

    #[test]
    fn a_project_submission_is_used_again_only_with_the_same_rights() -> TestResult {
        use crate::personal_uia_project::{
            SharedProjects, assistant_principal,
            tests::{Case, member, share},
        };
        use harw_home::project_registry::{PolicyChange, update_policy};

        let case = Case::new()?;
        share(&case.world.home)?;
        let first = &case.hosted.first;
        let project = case.project_id()?;
        let one = case.hosted.conversation(first, &project)?;
        let again = case.hosted.conversation(first, &project)?;
        assert!(same_rights(&one, &again));
        let other = case.hosted.conversation(&case.hosted.second, &project)?;
        assert!(!same_rights(&one, &other));

        let shared = SharedProjects::current(&case.world.home, &case.hosted.remote)?
            .ok_or("sharing is on")?;
        let member = member(first);
        let listed = shared.visit(first, &member).list()?;
        update_policy(
            &case.world.home,
            &harw_home::ProjectId::try_from(project.as_str().to_owned())?,
            &assistant_principal(&first.instance)?,
            listed[0].revision,
            PolicyChange {
                read_general: Some(true),
                ..PolicyChange::default()
            },
        )?;
        let changed = case.hosted.conversation(first, &project)?;
        assert!(!same_rights(&one, &changed));
        // Without a memory there is nothing that could be equal.
        let mut unread = changed;
        unread.context = None;
        assert!(!same_rights(&unread, &unread));
        Ok(())
    }
}
