//! Laufzeit-Adapter für Traumläufe (Plan D5).
//!
//! # Beschreibung
//! Der provider- und transkriptfreie Kern liegt in
//! [`harw_ops::dream_run`]; dieses Modul liefert die beiden Zutaten, die nur
//! die Laufzeit hat, und bündelt sie zu einem [`RuntimeDreamLauncher`]:
//!
//! - [`build_recent_dream_context`]: gedeckelte, deterministische Sicht auf
//!   die jüngsten dauerhaften Gespräche des Profils (fail-closed bei
//!   Symlinks, Provenienz-Brüchen oder Fehlern; Größenlimits beenden den Scan
//!   Traum-Transkripte sind zur Vermeidung rekursiver Berichte ausgeschlossen.
//!   Kanonische Personal-UIA-Transkripte bleiben auch bei einem falsch
//!   gewählten Profilpfad außerhalb dieser Projektion).
//! - [`ProviderDreamReasoner`]: ein werkzeugloser Reflexions-Turn über
//!   `harw_core::run_turn` mit eigener Transkript-Provenienz
//!   (`gateway-dream:<job-id>`) und der internen Modellstelle
//!   `InternalModelPoint::DreamReflection`.
//!
//! Der Gateway-Scheduler (`harw-cli/src/gateway.rs`) und `/dream run`
//! (über `Arc<dyn DreamLauncher>` im `ServiceMap`) laufen beide über
//! [`RuntimeDreamLauncher`] und damit über denselben Kern.
//!
//! # Projektgedächtnis
//! Ein [`DreamScope`] legt fest, was ein Traum lesen darf. Ein Traum des Profils
//! sieht nur gewöhnliche Sitzungen, überspringt solche, die aus einem isolierten
//! Projekt gelesen haben, und beginnt nicht mit beschädigter Registry. Ein Traum
//! eines isolierten Projekts läuft nur von Hand und bleibt mit Quellen, Bericht,
//! Ledger und eigenem Transkript in dessen Teil.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_config::{InternalModelPoint, ResolvedConfig, resolve_internal_model};
use harw_core::{
    AgentSession, ModelProvider, PinnedModelProvider, TranscriptStateStore, TurnInput, TurnOutcome,
    run_turn,
};
use harw_extension_api::empty_extension_registry;
use harw_home::{ProjectMemoryState, ProjectRegistry, ResolvedHomeContext};
use harw_knowledge::KnowledgeStore;
use harw_memory::{ProjectPartStore, ReaderSession};
use harw_ops::dream_run::{
    DreamExecutionFence, DreamFuture, DreamLauncher, DreamReasoner, DreamRunError, DreamRunOutcome, DreamRunRequest,
    DreamSettings, DreamTrigger, run_dream,
};
use harw_protocol::{
    items::{ContentPart, TurnItem},
    uia::is_personal_author_item_id,
};
use harw_session_store::{
    JobStore, PartId, RecordKind, SessionPurpose, TranscriptStore, part_sessions_root,
};
use harw_types::{AgentRole, SessionId, ThreadRef};
use jiff::Timestamp;

use crate::project_memory::{
    bind_new_session, knowledge_matches, ledger_matches, prepare_project_home, recheck,
    session_store_part,
};

mod local_feedback;
#[cfg(unix)]
mod local_diary_source;
#[cfg(unix)]
mod local_diary_owner;
#[cfg(unix)]
pub use local_diary_owner::{LocalDiaryObserver, LocalDiaryPolicy, LocalDiaryProduct,
    DiaryObservationLimits, DiaryObservationRequirement, DreamDiaryJob,
    DreamDiaryReservation, DreamDiaryComputeLease};
pub use local_feedback::{LocalDreamFeedbackPolicy,LocalDreamFeedbackProduct,LocalDreamFeedbackObserver,
    DreamFeedbackRequirement,DreamFeedbackLimits,DreamFeedbackJob,DreamJobFeedbackSnapshot,
    DreamFeedbackReservation,DreamFeedbackComputeLease,DreamComputeRefusal};

/// Maximale Zahl dauerhafter Datensätze, die ein Traum-Kontext prüft; bei
/// Überschreitung wird der Scan kontrolliert abgebrochen.
pub const DREAM_CONTEXT_MAX_RECORDS: usize = 256;
/// Maximale UTF-8-Bytes des gerenderten Transkript-Kontexts.
pub const DREAM_CONTEXT_MAX_BYTES: usize = 16 * 1024;
/// Meldung jeder Sicherheitsverletzung beim Kontextaufbau (bewusst ohne
/// Details aus den Transkripten).
pub const DREAM_CONTEXT_SAFETY_VIOLATION: &str =
    "Dream-Kontext konnte wegen einer Sicherheitsverletzung nicht gebaut werden";
/// Präfix der Thread-Provenienz von Traum-Transkripten.
pub const DREAM_THREAD_PREFIX: &str = "gateway-dream:";

/// Transkript-Session eines Traum-Turns (`label` ist die pfadsichere
/// Job-Id bzw. `<job-id>-repair`).
#[must_use]
pub fn dream_session_id(label: &str) -> SessionId {
    SessionId::from_str(label)
}

/// Thread-Provenienz eines Traum-Turns, reproduzierbar über Neustarts.
#[must_use]
pub fn dream_thread_for_session(session_id: &SessionId) -> ThreadRef {
    ThreadRef::from_str(format!("{DREAM_THREAD_PREFIX}{}", session_id.as_str()))
}

/// Dauerhafte Zustandsgrenze der Traum-Turns unter `transcript_root`.
#[must_use]
pub fn build_dream_state_store(transcript_root: &Path) -> TranscriptStateStore {
    TranscriptStateStore::new(
        TranscriptStore::new(transcript_root),
        dream_thread_for_session,
    )
    .with_creation_purpose(SessionPurpose::Dream)
}

/// Session-Wurzel eines Profils nach `[session] store_dir` (leer →
/// `sessions`, relativ → unter dem Profil, absolut → wie angegeben) — die
/// Auflösung von `harw-cli`s `profile_sessions_root`, ohne anzulegen.
#[must_use]
pub fn transcript_root_for_profile(profile_dir: &Path, config: &ResolvedConfig) -> PathBuf {
    let configured = config.harness.session.store_dir.trim();
    if configured.is_empty() {
        return profile_dir.join("sessions");
    }
    let path = Path::new(configured);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        profile_dir.join(path)
    }
}

/// Baut eine gedeckelte, deterministische Projektion der jüngsten
/// dauerhaften Gespräche des Profils für einen Traum-Turn.
///
/// # Beschreibung
/// Transkript-Inhalte sind untrusted historische Daten. Defekte oder
/// unlesbare reguläre Dateien werden als fremdes Rauschen ignoriert; ein
/// Symlink oder ein Provenienz-Bruch ist eine Sicherheitsverletzung und
/// lässt den ganzen Lauf fail-closed scheitern. Dream-Transkripte und
/// kanonische Personal-UIA-Verläufe werden als ganze Session ausgeschlossen,
/// auch wenn letztere im konfigurierten Profilverzeichnis liegen.
///
/// # Fehler
/// Gibt [`DREAM_CONTEXT_SAFETY_VIOLATION`] zurück, wenn ein Transkript ein
/// Symlink ist, das Transkriptverzeichnis oder Dateimetadaten nicht gelesen
/// werden können, ein Eintrag während der Verzeichnisauflistung fehlschlägt
/// oder die Provenienz eines Datensatzes nicht zur Session passt.
/// Überschreitungen von [`DREAM_CONTEXT_MAX_RECORDS`] oder
/// [`DREAM_CONTEXT_MAX_BYTES`] beenden den Scan dagegen kontrolliert und geben
/// den bis dahin gesammelten Kontext zurück.
pub fn build_recent_dream_context(transcript_root: &Path) -> Result<String, String> {
    recent_dream_context(transcript_root, None, &HashSet::new())
}

/// Reflection is a different purpose from replaying a live model turn.
/// Admit literal conversational text only. Never resolve media or inherit
/// workspace attachment bodies, legacy file snapshots, tool payloads or
/// hidden reasoning through the ordinary model-history projection.
fn reflection_text(item: TurnItem) -> Option<(&'static str, String)> {
    let (role, content) = match item {
        TurnItem::UserMessage(message) => ("Nutzerin", message.content),
        TurnItem::AssistantMessage(message) => ("Assistent", message.content),
        _ => return None,
    };
    let mut text = String::new();
    for part in content {
        if let ContentPart::Text { text: part } = part {
            text.push_str(&part);
        }
    }
    if text.is_empty() {
        return None;
    }
    Some((role, text))
}

/// [`build_recent_dream_context`] mit wählbarem Bereich: ohne `part` die
/// gewöhnlichen Sitzungen, sonst genau die des Teils. Sitzungen in `skip`
/// werden nicht geöffnet.
fn recent_dream_context(
    transcript_root: &Path,
    part: Option<&PartId>,
    skip: &HashSet<SessionId>,
) -> Result<String, String> {
    let directory = match part {
        None => transcript_root.to_path_buf(),
        Some(part) => match part_sessions_root(transcript_root, part) {
            Ok(Some(directory)) => directory,
            Ok(None) => return Ok(String::new()),
            Err(_) => return Err(DREAM_CONTEXT_SAFETY_VIOLATION.to_owned()),
        },
    };
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(_) => return Err(DREAM_CONTEXT_SAFETY_VIOLATION.to_owned()),
    };

    let mut sessions = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| DREAM_CONTEXT_SAFETY_VIOLATION.to_owned())?;
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
            continue;
        }

        let metadata =
            fs::symlink_metadata(&path).map_err(|_| DREAM_CONTEXT_SAFETY_VIOLATION.to_owned())?;
        if metadata.file_type().is_symlink() {
            return Err(DREAM_CONTEXT_SAFETY_VIOLATION.to_owned());
        }
        if !metadata.is_file() {
            continue;
        }

        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Ok(session_id) = SessionId::try_from(stem.to_owned()) else {
            continue;
        };
        if skip.contains(&session_id) {
            continue;
        }
        let modified_at = metadata
            .modified()
            .map_err(|_| DREAM_CONTEXT_SAFETY_VIOLATION.to_owned())?;
        sessions.push((session_id, modified_at));
    }

    // Neueste Sessions zuerst; die Id als Tie-Break macht gleiche mtimes
    // über Dateisysteme und Auflistungsreihenfolgen reproduzierbar.
    sessions.sort_by(|(left_id, left_modified), (right_id, right_modified)| {
        right_modified
            .cmp(left_modified)
            .then_with(|| left_id.as_str().cmp(right_id.as_str()))
    });

    // Auch die Sitzungen eines Teils werden über die Sitzungswurzel gelesen:
    // nur dort liegt ihre Route.
    let transcripts = TranscriptStore::new(transcript_root);
    let mut examined_records = 0_usize;
    let mut context = String::new();
    'sessions: for (session_id, _) in sessions {
        // The transcript reader resolves routes independently of enumeration.
        // Never follow a changed route into a different project.
        if harw_session_store::session_part(transcript_root, &session_id)
            .map_err(|_| DREAM_CONTEXT_SAFETY_VIOLATION.to_owned())?.as_ref() != part
        { return Err(DREAM_CONTEXT_SAFETY_VIOLATION.to_owned()); }
        let reader = match transcripts.reader(&session_id) {
            Ok(reader) => reader,
            // Eine Datei kann während des Scans verschwinden oder defekt
            // werden; sie ist kein Modell-Input, ihr Rohfehler bleibt draußen.
            Err(_) => continue,
        };

        let mut messages = Vec::new();
        let mut discard_session = false;
        for record in reader {
            examined_records = examined_records.saturating_add(1);
            if examined_records > DREAM_CONTEXT_MAX_RECORDS {
                break 'sessions;
            }

            let record = match record {
                Ok(record) => record,
                Err(_) => {
                    // Nie ein Präfix eines defekten Transkripts nutzen: ein
                    // kaputter letzter Datensatz ließe einen halben Turn
                    // autoritativ aussehen.
                    discard_session = true;
                    break;
                }
            };
            if record.session_id != session_id {
                return Err(DREAM_CONTEXT_SAFETY_VIOLATION.to_owned());
            }
            // Authority-tagged internal use is not consent for reuse as
            // experience. Also exclude a damaged or displaced purpose marker.
            if SessionPurpose::from_opening_record(&record).is_some()
                || (record.kind == RecordKind::Lifecycle
                    && record.payload.get("marker").and_then(serde_json::Value::as_str)
                        == Some("harw_session_purpose"))
                || record.thread.as_str().starts_with(DREAM_THREAD_PREFIX)
            {
                discard_session = true;
                break;
            }
            // A retained completion receipt can outlive the author row after
            // a transcript rewrite. Its reference is enough to exclude the
            // entire conversation, even if the reply was seen first.
            if record.kind == RecordKind::Lifecycle
                && record
                    .payload
                    .get("user_message")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|id| harw_types::ItemId::try_from_str(id).ok())
                    .as_ref()
                    .is_some_and(is_personal_author_item_id)
            {
                discard_session = true;
                break;
            }
            if record.kind != RecordKind::Item {
                continue;
            }
            match serde_json::from_value::<TurnItem>(record.payload) {
                // The coordinator assigns this identifier before the first
                // user item is persisted, so an incomplete turn is private too.
                Ok(TurnItem::UserMessage(message)) if is_personal_author_item_id(&message.id) => {
                    discard_session = true;
                    break;
                }
                // A personal conversation may begin with an assistant opening.
                // There may never be a user item or submit receipt to identify it.
                Ok(item) if harw_protocol::uia::is_personal_interaction_item_id(item.id()) => {
                    discard_session = true;
                    break;
                }
                Ok(item) => {
                    if let Some(message) = reflection_text(item) {
                        messages.push(message);
                    }
                }
                Err(_) => {
                    discard_session = true;
                    break;
                }
            }
        }
        if discard_session {
            continue;
        }

        if harw_session_store::session_part(transcript_root, &session_id)
            .map_err(|_| DREAM_CONTEXT_SAFETY_VIOLATION.to_owned())?.as_ref() != part
        { return Err(DREAM_CONTEXT_SAFETY_VIOLATION.to_owned()); }
        for (role, text) in messages {
            // Geheimnisse schwärzen, bevor Transkripttext ein Modell erreicht.
            let text = harw_memory::facts::redact(&text);
            let rendered = format!("[{role} | {}]\n{text}\n\n", session_id.as_str());
            if context.len().saturating_add(rendered.len()) > DREAM_CONTEXT_MAX_BYTES {
                break 'sessions;
            }
            context.push_str(&rendered);
        }
    }

    Ok(context)
}

/// Werkzeugloser Reflexions-Turn über einen [`ModelProvider`].
///
/// # Beschreibung
/// Jeder Aufruf ist eine frische `AgentSession` (Rolle `Assistant`, leere
/// Extension-Registry, also keine Werkzeuge) mit Session-Id = `label` und
/// Transkript unter `gateway-dream:<label>`. Ist für
/// `InternalModelPoint::DreamReflection` ein eigenes Modell konfiguriert,
/// wird der Provider darauf gepinnt.
pub struct ProviderDreamReasoner {
    provider: Arc<dyn ModelProvider>,
    transcript_root: PathBuf,
    config: Arc<ResolvedConfig>,
    /// Kontext eines isolierten Projekts: das Transkript des Traums wird vor dem
    /// Turn an dessen Teil gebunden.
    part_context: Option<Arc<ResolvedHomeContext>>,
}

impl std::fmt::Debug for ProviderDreamReasoner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderDreamReasoner")
            .field("transcript_root", &self.transcript_root)
            .finish_non_exhaustive()
    }
}

impl ProviderDreamReasoner {
    /// Baut den Reasoner.
    #[must_use]
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        transcript_root: PathBuf,
        config: Arc<ResolvedConfig>,
    ) -> Self {
        Self {
            provider,
            transcript_root,
            config,
            part_context: None,
        }
    }

    /// Der wirksame Provider (Hauptmodell oder gepinnte interne Modellstelle).
    fn effective_provider(&self) -> Arc<dyn ModelProvider> {
        let resolved = resolve_internal_model(&self.config, InternalModelPoint::DreamReflection);
        if resolved.is_main_model() {
            return Arc::clone(&self.provider);
        }
        tracing::debug!(
            point = InternalModelPoint::DreamReflection.key(),
            model = resolved.model.as_deref().unwrap_or(""),
            "dream.internal_model"
        );
        Arc::new(PinnedModelProvider::new(
            Arc::clone(&self.provider),
            resolved
                .provider
                .as_deref()
                .map(harw_types::ProviderId::from),
            resolved.model.as_deref().map(harw_types::ModelId::from),
        ))
    }
}

/// Keep unrequested actions out of the general turn loop. An empty registry
/// alone still lets a provider submit tool arguments for persistence and
/// trigger a follow-up round. Dream's only output is a reviewable text reply.
struct DreamModel<'a> {
    provider:Arc<dyn ModelProvider>,
    check:Option<&'a (dyn Fn()->Result<(),String>+Send+Sync)>,
}

impl ModelProvider for DreamModel<'_> {
    fn respond<'a>(&'a self, mut request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
        Box::pin(async move {
            if !request.tools.is_empty() {
                return Err(harw_core::ModelError::RequestFailed(
                    "Dream cannot advertise tools".into(),
                ));
            }
            request.stream = None;
            if let Some(check)=self.check { check().map_err(harw_core::ModelError::RequestFailed)?; }
            let mut reply = self.provider.respond(request).await?;
            if let Some(check)=self.check { check().map_err(harw_core::ModelError::RequestFailed)?; }
            if !reply.tool_calls.is_empty() || reply.stop == harw_core::model::StopReason::ToolUse {
                return Err(harw_core::ModelError::RequestFailed(
                    "Dream cannot request tools".into(),
                ));
            }
            reply.reasoning = None;
            Ok(reply)
        })
    }

    fn pinned_model_id(&self) -> Option<String> {
        self.provider.pinned_model_id()
    }

    fn pinned_provider_id(&self) -> Option<String> {
        self.provider.pinned_provider_id()
    }

    fn pacing_wait(&self) -> Option<std::time::Duration> {
        self.provider.pacing_wait()
    }
}

impl ProviderDreamReasoner {
    fn reflect_turn<'a>(&'a self,label:&'a str,prompt:&'a str,
        control:Option<harw_core::turn_loop::TurnControl>,
        check:Option<&'a (dyn Fn()->Result<(),String>+Send+Sync)>)
        ->DreamFuture<'a,Result<String,String>> {
        Box::pin(async move {
            if let Some(check)=check { check()?; }
            if let Some(context) = &self.part_context {
                bind_new_session(context, &self.transcript_root, &dream_session_id(label))
                    .map_err(|error| error.to_string())?;
            }
            if let Some(check)=check { check()?; }
            let store = build_dream_state_store(&self.transcript_root);
            let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut session = AgentSession::new_with_id(
                dream_session_id(label),AgentRole::Assistant,None,empty_extension_registry(),event_tx,
            );
            let provider=DreamModel { provider:self.effective_provider(),check };
            let mut input=TurnInput::user(prompt);
            if let Some(control)=control { input=input.with_control(control); }
            match run_turn(&mut session,&provider,&store,input).await {
                Ok(TurnOutcome::Completed)=>{},
                Ok(other)=>return Err(format!("Traum-Turn nicht abgeschlossen ({other:?})")),
                Err(error)=>return Err(error.to_string()),
            }
            self.may_write()?;
            if let Some(check)=check { check()?; }
            Ok(last_assistant_text(&session))
        })
    }
}

impl DreamReasoner for ProviderDreamReasoner {
    fn reflect<'a>(&'a self,label:&'a str,prompt:&'a str)->DreamFuture<'a,Result<String,String>> {
        self.reflect_turn(label,prompt,None,None)
    }

    fn reflect_fenced<'a>(&'a self,label:&'a str,prompt:&'a str,fence:&'a DreamExecutionFence<'_>)
        ->DreamFuture<'a,Result<String,String>> {
        Box::pin(async move {
            use harw_core::{cancel::{CancelReason,CancelToken},turn_loop::{TurnControl,TurnLimits}};
            let remaining=fence.remaining()?;
            let cancel=CancelToken::new();
            let control=TurnControl::new().with_cancel(cancel.clone()).with_limits(TurnLimits {
                wall_time:remaining,max_tool_calls:0,..TurnLimits::unlimited()
            });
            let check=||fence.ensure_current();
            let turn=self.reflect_turn(label,prompt,Some(control),Some(&check));
            tokio::pin!(turn);
            let timeout=tokio::time::sleep_until(tokio::time::Instant::from_std(fence.deadline()));
            tokio::pin!(timeout);
            let mut pulse=tokio::time::interval(std::time::Duration::from_millis(500));
            pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _=&mut timeout=>{
                        cancel.cancel(CancelReason::Budget);
                        // Let the actual turn observe cancellation and finish
                        // its own lifecycle. Never detach a reflection.
                        let _=turn.as_mut().await;
                        return Err("Traum-Budget überschritten".into());
                    }
                    _=pulse.tick()=>{
                        if let Err(refusal)=check() {
                            cancel.cancel(CancelReason::Budget);
                            let _=turn.as_mut().await;
                            return Err(refusal);
                        }
                    }
                    reply=&mut turn=>{
                        check()?;
                        return reply;
                    }
                }
            }
        })
    }

    /// Prüft bei einem isolierten Projekt dessen Kontext erneut; ein Traum des
    /// Profils darf immer schreiben.
    fn may_write(&self) -> Result<(), String> {
        match &self.part_context {
            Some(context) => recheck(context).map_err(|error| error.to_string()),
            None => Ok(()),
        }
    }
}

/// Letzter nicht leerer Assistententext einer Session.
fn last_assistant_text(session: &AgentSession) -> String {
    session
        .history()
        .to_model_messages()
        .into_iter()
        .rev()
        .find_map(|message| match message {
            harw_core::ModelMessage::Assistant { text } if !text.trim().is_empty() => Some(text),
            _ => None,
        })
        .unwrap_or_default()
}

/// Was ein Traum lesen und wohin er schreiben darf.
#[derive(Clone)]
pub enum DreamScope {
    /// Die gewöhnlichen Sitzungen eines Profils.
    Profile {
        /// Root-Space mit der Projekt-Registry.
        home: PathBuf,
        /// Verzeichnis des Profils.
        profile_dir: PathBuf,
    },
    /// Ein isoliertes Projekt: nur sein Teil.
    Part(Arc<ResolvedHomeContext>),
}

impl DreamScope {
    /// Der Bereich zum aufgelösten Kontext einer Sitzung.
    #[must_use]
    pub fn for_context(context: &Arc<ResolvedHomeContext>) -> Self {
        if context.memory.state() == ProjectMemoryState::Isolated {
            Self::Part(Arc::clone(context))
        } else {
            Self::Profile {
                home: context.home.clone(),
                profile_dir: context.profile_dir.clone(),
            }
        }
    }
}

/// Sitzungen, die aus einem isolierten Projekt gelesen haben. Ein Traum des
/// Profils darf sie nicht sehen.
///
/// Eine unlesbare Registry oder ein einziger unlesbarer Teil verhindert den
/// Traum: die Liste wäre unvollständig.
fn reader_sessions(home: &Path, profile_dir: &Path) -> Result<HashSet<SessionId>, DreamRunError> {
    let unverified = || {
        DreamRunError::Failed(
            "Traum nicht gestartet: die Projekt-Registry oder ein isoliertes Projekt ist nicht \
             prüfbar"
                .to_owned(),
        )
    };
    ProjectRegistry::load_with_part_bases(home, &[profile_dir.to_path_buf()])
        .map_err(|_| unverified())?;
    // Ein fehlendes Verzeichnis ist eine leere Liste.
    let parts = ProjectPartStore::new(harw_home::project_parts_dir(profile_dir))
        .list()
        .map_err(|_| unverified())?;
    Ok(parts
        .iter()
        .flat_map(|part| part.readers())
        .map(ReaderSession::session)
        .map(SessionId::from_str)
        .collect())
}

/// Der gemeinsame Starter für Gateway-Scheduler und `/dream run`.
///
/// # Beschreibung
/// Baut je Lauf den Transkript-Kontext ([`build_recent_dream_context`]),
/// liest die Einstellungen aus der Konfiguration und ruft
/// [`harw_ops::dream_run::run_dream`] mit dem [`ProviderDreamReasoner`].
/// Jeder Lauf benötigt ein Job-Ledger und erscheint darin als `JobKind::Dream`.
pub struct RuntimeDreamLauncher {
    reasoner: Arc<dyn DreamReasoner>,
    knowledge: Arc<KnowledgeStore>,
    jobs: Option<Arc<JobStore>>,
    transcript_root: PathBuf,
    settings: DreamSettings,
    /// `None` bei [`Self::new`] und [`Self::with_reasoner`]: keine Prüfung des
    /// Projektgedächtnisses.
    scope: Option<DreamScope>,
    local_feedback:Option<local_feedback::LocalDreamFeedbackOwner>,
    #[cfg(unix)]
    local_diary:Option<local_diary_owner::LocalDiaryOwner>,
}

impl std::fmt::Debug for RuntimeDreamLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = f.debug_struct("RuntimeDreamLauncher");
        // Bei einem isolierten Projekt nennt der Pfad dessen Teil.
        if !matches!(self.scope, Some(DreamScope::Part(_))) {
            out.field("knowledge", &self.knowledge.root());
        }
        out.field("ledger", &self.jobs.is_some())
            .field("transcript_root", &self.transcript_root)
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl RuntimeDreamLauncher {
    /// Baut den Starter über einem Modell.
    ///
    /// # Argumente
    /// Vor dem Start ist ein bestätigter Bereich über `for_scope` oder
    /// `with_scope` erforderlich. Ein ungebundener Starter verweigert den Lauf.
    ///
    /// - `provider`: Modell der Montage (Traum-Turns sind werkzeuglos).
    /// - `knowledge`: Wissensspeicher des Profils.
    /// - `jobs`: Job-Ledger des Profils (`JobStore::new(<profil>)`).
    /// - `transcript_root`: Session-Wurzel des Profils
    ///   ([`transcript_root_for_profile`]).
    /// - `config`: aufgelöste Konfiguration (`[dream]`, Diary-Aufbewahrung,
    ///   interne Modellstelle).
    #[must_use]
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        knowledge: Arc<KnowledgeStore>,
        jobs: Option<Arc<JobStore>>,
        transcript_root: PathBuf,
        config: Arc<ResolvedConfig>,
    ) -> Self {
        let settings = DreamSettings::from_config(&config);
        let reasoner = Arc::new(ProviderDreamReasoner::new(
            provider,
            transcript_root.clone(),
            config,
        ));
        Self::with_reasoner(reasoner, knowledge, jobs, transcript_root, settings)
    }

    /// Wie [`Self::new`], aber für den Bereich `scope`.
    ///
    /// Bei [`DreamScope::Part`] sind `knowledge` und `jobs` die des Teils
    /// ([`crate::project_memory::knowledge_store`],
    /// [`crate::project_memory::job_store_root`]); `transcript_root` bleibt die
    /// Session-Wurzel des Profils. Passt etwas nicht, scheitert
    /// [`DreamLauncher::launch`], bevor es etwas schreibt.
    #[must_use]
    pub fn for_scope(
        provider: Arc<dyn ModelProvider>,
        knowledge: Arc<KnowledgeStore>,
        jobs: Option<Arc<JobStore>>,
        transcript_root: PathBuf,
        config: Arc<ResolvedConfig>,
        scope: DreamScope,
    ) -> Self {
        let settings = DreamSettings::from_config(&config);
        let mut reasoner = ProviderDreamReasoner::new(provider, transcript_root.clone(), config);
        if let DreamScope::Part(context) = &scope {
            reasoner.part_context = Some(Arc::clone(context));
        }
        Self::with_reasoner(
            Arc::new(reasoner),
            knowledge,
            jobs,
            transcript_root,
            settings,
        )
        .with_scope(scope)
    }

    /// Setzt den Bereich. Den Reasoner bindet nur [`Self::for_scope`] an einen
    /// Teil, deshalb ist dieser Builder nicht öffentlich.
    #[must_use]
    pub(crate) fn with_scope(mut self, scope: DreamScope) -> Self {
        // Ein Bericht über viele Sitzungen hat keine einzelne Herkunft, auch
        // wenn der Speicher der Sitzung seine Einträge mit einer versieht.
        let labelled = !self.knowledge.write_origin().is_unknown();
        if labelled && matches!(scope, DreamScope::Profile { .. }) {
            self.knowledge = Arc::new(KnowledgeStore::new(self.knowledge.root()));
        }
        self.scope = Some(scope);
        self
    }

    /// Unscoped instances cannot launch. Production uses `for_scope`.
    /// Baut den Starter über einem beliebigen [`DreamReasoner`] (Tests,
    /// fremde Kompositionen).
    #[must_use]
    pub fn with_reasoner(
        reasoner: Arc<dyn DreamReasoner>,
        knowledge: Arc<KnowledgeStore>,
        jobs: Option<Arc<JobStore>>,
        transcript_root: PathBuf,
        settings: DreamSettings,
    ) -> Self {
        Self {
            reasoner,
            knowledge,
            jobs,
            transcript_root,
            settings,
            scope: None,
            local_feedback:None,
            #[cfg(unix)]
            local_diary:None,
        }
    }

    /// Die wirksamen Einstellungen.
    #[must_use]
    pub fn settings(&self) -> &DreamSettings {
        &self.settings
    }

    /// Der Wissensspeicher.
    #[must_use]
    pub fn knowledge(&self) -> &Arc<KnowledgeStore> {
        &self.knowledge
    }

    /// Prüft den Bereich vor jedem Schreiben und liefert, was der Traum lesen
    /// darf: den Teil (sonst gewöhnliche Sitzungen) und die auszulassenden
    /// Sitzungen.
    fn admit(
        &self,
        trigger: DreamTrigger,
    ) -> Result<(Option<PartId>, HashSet<SessionId>), DreamRunError> {
        let context = match &self.scope {
            None => return Err(DreamRunError::Failed("Traum ohne bestätigten Speicherbereich".into())),
            Some(DreamScope::Profile { home, profile_dir }) => {
                if self.knowledge.root() != harw_home::knowledge_dir(profile_dir)
                    || !self.knowledge.write_origin().is_unknown()
                    || self.jobs.as_ref().is_none_or(|jobs| jobs.root() != profile_dir.join("jobs"))
                {
                    return Err(DreamRunError::Failed("Fremder Traumspeicher".into()));
                }
                return Ok((None, reader_sessions(home, profile_dir)?));
            }
            Some(DreamScope::Part(context)) => context,
        };
        let refused =
            |reason: &str| DreamRunError::Failed(format!("Traum nicht gestartet: {reason}"));
        if trigger != DreamTrigger::Manual {
            return Err(refused("ein isoliertes Projekt träumt nur auf Anforderung"));
        }
        let origin = crate::project_memory::knowledge_origin(
            &crate::project_memory::write_origin(context),
        );
        let own_stores = knowledge_matches(context, &self.knowledge)
            && matches!(&origin, harw_knowledge::KnowledgeOrigin::Project(_))
            && self.knowledge.write_origin() == &origin
            && self.jobs.as_ref().is_some_and(|jobs| ledger_matches(context, jobs));
        if !own_stores {
            return Err(refused(
                "Wissensspeicher oder Ledger gehört nicht zum isolierten Projekt",
            ));
        }
        let unusable = "das Gedächtnis des isolierten Projekts ist nicht nutzbar";
        prepare_project_home(context).map_err(|_| refused(unusable))?;
        match session_store_part(context) {
            Ok(Some(part)) => Ok((Some(part), HashSet::new())),
            Ok(None) | Err(_) => Err(refused(unusable)),
        }
    }
}

// Retain the reviewed exclusion set only for this launch. A newly recorded
// reader invalidates the frozen prompt before reuse or publication.
struct AdmittedDream<'a> {
    host: &'a RuntimeDreamLauncher,
    part: Option<PartId>,
    excluded: HashSet<SessionId>,
}

impl RuntimeDreamLauncher {
    /// Preserve the original single-lane contract exactly. Only when both
    /// independently installed owners exist does a new aggregate pin bind
    /// them to the same actual Dream admission.
    fn local_observation_contract(&self)->Option<harw_types::ContentDigest> {
        let feedback=self.local_feedback.as_ref().map(|owner|owner.contract);
        #[cfg(unix)]
        let diary=self.local_diary.as_ref().map(|owner|owner.contract);
        #[cfg(not(unix))]
        let diary=None;
        match (feedback,diary) {
            (Some(feedback),Some(diary))=>{
                let mut bytes=Vec::with_capacity(96);
                bytes.extend_from_slice(b"harw.dream.local-observations/v1");
                bytes.extend_from_slice(feedback.as_bytes());
                bytes.extend_from_slice(diary.as_bytes());
                Some(harw_types::ContentDigest::of(&bytes))
            }
            (Some(single),None)|(None,Some(single))=>Some(single),
            (None,None)=>None,
        }
    }
}

impl DreamReasoner for AdmittedDream<'_> {
    fn local_observation_contract(&self)->Option<harw_types::ContentDigest> {
        self.host.local_observation_contract()
    }

    fn observe_admitted<'a>(&'a self,fence:&'a DreamExecutionFence<'_>)->DreamFuture<'a,Result<(),String>> {
        Box::pin(async move {
            local_feedback::observe(self,fence).await?;
            #[cfg(unix)]
            local_diary_owner::observe(self,fence).await?;
            Ok(())
        })
    }

    fn reflect<'a>(&'a self, label: &'a str, prompt: &'a str)
        -> DreamFuture<'a, Result<String, String>>
    {
        Box::pin(async move {
            self.may_write()?;
            let reply = self.host.reasoner.reflect(label, prompt).await?;
            self.may_write()?;
            Ok(reply)
        })
    }

    fn reflect_fenced<'a>(&'a self,label:&'a str,prompt:&'a str,fence:&'a DreamExecutionFence<'_>)
        ->DreamFuture<'a,Result<String,String>> {
        Box::pin(async move {
            self.may_write()?;
            let reply=self.host.reasoner.reflect_fenced(label,prompt,fence).await?;
            self.may_write()?;
            Ok(reply)
        })
    }

    fn may_write(&self) -> Result<(), String> {
        let changed = || "Freigabe der Traumquellen hat sich geändert".to_owned();
        match self.host.scope.as_ref().ok_or_else(changed)? {
            DreamScope::Profile { home, profile_dir } => {
                if self.part.is_some()
                    || reader_sessions(home, profile_dir).map_err(|_| changed())? != self.excluded
                { return Err(changed()); }
            }
            DreamScope::Part(context) => {
                recheck(context).map_err(|_| changed())?;
                if self.part.is_none() || session_store_part(context).map_err(|_| changed())? != self.part
                    || !knowledge_matches(context, &self.host.knowledge)
                    || self.host.jobs.as_ref().is_none_or(|jobs| !ledger_matches(context, jobs))
                { return Err(changed()); }
            }
        }
        self.host.reasoner.may_write()
    }
}

impl DreamLauncher for RuntimeDreamLauncher {
    fn launch(
        &self,
        trigger: DreamTrigger,
    ) -> DreamFuture<'_, Result<DreamRunOutcome, DreamRunError>> {
        Box::pin(async move {
            let (part, skip) = self.admit(trigger)?;
            let jobs = self.jobs.as_deref().ok_or_else(|| {
                DreamRunError::Failed("Traum-Starter benötigt ein gebundenes Job-Ledger".into())
            })?;
            // Vor jedem Turn bauen: eine Sicherheitsverletzung endet sofort,
            // es entsteht kein Bericht aus einer partiellen Sicht.
            let transcript_context =
                recent_dream_context(&self.transcript_root, part.as_ref(), &skip)
                    .map_err(DreamRunError::Failed)?;
            let admitted = AdmittedDream { host: self, part, excluded: skip };
            admitted.may_write().map_err(DreamRunError::Failed)?;
            run_dream(
                &admitted,
                DreamRunRequest {
                    knowledge: &self.knowledge,
                    jobs: Some(jobs),
                    transcript_context: &transcript_context,
                    settings: &self.settings,
                    trigger,
                    now: Timestamp::now(),
                },
            )
            .await
        })
    }

    /// Nur ein an einen Teil gebundener Starter nennt seine Wurzel.
    ///
    /// Ohne [`DreamScope::Part`] liest ein Traum gewöhnliche Sitzungen, auch
    /// wenn sein Speicher der eines Teils ist. Nennte er dessen Wurzel, ließe
    /// `/dream run` ihn zu und trüge diese Sitzungen in das isolierte Projekt.
    fn knowledge_root(&self) -> Option<PathBuf> {
        match &self.scope {
            Some(DreamScope::Part(_)) => Some(self.knowledge.root().to_path_buf()),
            Some(DreamScope::Profile { .. }) | None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_memory::fixture::{Reads, World, files, part_root};
    use crate::project_memory::knowledge_store;
    use crate::test_support::{TestError, TestResult};
    use harw_knowledge::dream::read_scheduler_state;

    fn ctx<E: std::fmt::Display>(context: &'static str) -> impl FnOnce(E) -> TestError {
        move |error| TestError::Unexpected(format!("{context}: {error}"))
    }

    fn append_user_transcript_item(
        root: &Path,
        session_id: &SessionId,
        thread: ThreadRef,
        sequence: u64,
        text: &str,
    ) -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text(text);
        let item = history
            .items()
            .first()
            .ok_or_else(|| TestError::Unexpected("history has a turn item".into()))?;
        let record = harw_session_store::TranscriptRecord::new(
            session_id.clone(),
            thread,
            sequence,
            Timestamp::now(),
            RecordKind::Item,
            serde_json::to_value(item).map_err(ctx("serialize transcript item"))?,
        );
        TranscriptStore::new(root)
            .append(&record)
            .map_err(ctx("append transcript record"))?;
        Ok(())
    }

    #[test]
    fn internal_session_is_not_experience_even_under_an_ordinary_thread_name() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("temp"))?;
        let session = SessionId::from_str("internal");
        let thread = ThreadRef::from_str("cli:ordinary");
        TranscriptStore::new(dir.path()).ensure_session_purpose(
            &session, &thread, SessionPurpose::Internal,
        ).map_err(ctx("purpose"))?;
        append_user_transcript_item(dir.path(), &session, thread, 1, "internal text")?;
        assert!(build_recent_dream_context(dir.path()).map_err(ctx("filter"))?.is_empty());
        Ok(())
    }

    #[test]
    fn dream_context_only_projects_literal_conversation_text() -> TestResult {
        use harw_protocol::items::{AssistantMessageItem, ContentPart, UserMessageItem};
        use harw_types::ItemId;

        let tmp = tempfile::tempdir().map_err(ctx("profile directory"))?;
        let session = SessionId::from_str("reflection-fixture");
        let thread = ThreadRef::from_str("cli:reflection-fixture");
        let store = TranscriptStore::new(tmp.path());
        let rows = [
            TurnItem::UserMessage(UserMessageItem {
                id: ItemId::new(),
                content: vec![
                    ContentPart::Text { text: "ordinary request".into() },
                    ContentPart::ImageUrl { url: "https://example.invalid/fixture-image".into(), detail: None },
                ],
                files: Vec::new(),
                file_context: serde_json::json!([{
                    "path": "fixture.txt",
                    "utf8_text": "legacy fixture payload",
                    "size_bytes": "legacy fixture payload".len(),
                    "content_digest": harw_types::ContentDigest::of(b"legacy fixture payload"),
                }]).to_string(),
            }),
            TurnItem::UserMessage(UserMessageItem {
                id: ItemId::new(),
                content: vec![ContentPart::Text { text: "second request".into() }],
                files: Vec::new(),
                file_context: "harw.workspace-files.v1\nscoped fixture payload".into(),
            }),
            TurnItem::AssistantMessage(AssistantMessageItem {
                id: ItemId::new(),
                content: vec![
                    ContentPart::Text { text: "ordinary response".into() },
                    ContentPart::ImageUrl { url: "https://example.invalid/assistant-image".into(), detail: None },
                ],
                phase: None,
            }),
        ];
        for (sequence, item) in rows.iter().enumerate() {
            store.append(&harw_session_store::TranscriptRecord::new(
                session.clone(), thread.clone(), sequence as u64, Timestamp::now(),
                RecordKind::Item, serde_json::to_value(item).map_err(ctx("serialize item"))?,
            )).map_err(ctx("append item"))?;
        }
        let projected = build_recent_dream_context(tmp.path()).map_err(ctx("build context"))?;
        assert!(projected.contains("ordinary request"));
        assert!(projected.contains("second request"));
        assert!(projected.contains("ordinary response"));
        assert!(!projected.contains("legacy fixture payload"));
        assert!(!projected.contains("scoped fixture payload"));
        assert!(!projected.contains("fixture.txt"));
        assert!(!projected.contains("example.invalid"));
        assert!(!projected.contains("[image"));
        assert!(!projected.contains("workspace file data unavailable"));
        Ok(())
    }

    #[test]
    fn dream_context_redacts_secrets_before_they_reach_the_model() -> TestResult {
        let tmp = tempfile::tempdir().map_err(ctx("temp dir"))?;
        let session = SessionId::from_str("secret-session");
        append_user_transcript_item(
            tmp.path(),
            &session,
            ThreadRef::from_str("cli:secret-session"),
            0,
            "mein key = sk-abcdefghijklmnopqrstuvwxyz bitte merken",
        )?;
        let context = build_recent_dream_context(tmp.path()).map_err(ctx("build context"))?;
        assert!(
            !context.contains("sk-abcdefghijklmnopqrstuvwxyz"),
            "{context}"
        );
        assert!(context.contains("[redacted]"));
        Ok(())
    }

    #[test]
    fn dream_context_uses_durable_conversation_and_excludes_dream_transcripts() -> TestResult {
        let tmp = tempfile::tempdir().map_err(ctx("temp dir"))?;
        let interactive = SessionId::from_str("interactive-session");
        append_user_transcript_item(
            tmp.path(),
            &interactive,
            ThreadRef::from_str("cli:interactive-session"),
            0,
            "offener Faden: sichere Transkripte",
        )?;
        let dream = dream_session_id("dream-20260718T081500");
        append_user_transcript_item(
            tmp.path(),
            &dream,
            dream_thread_for_session(&dream),
            0,
            "DIESER TRAUM DARF NICHT ZURUECK IN DEN PROMPT",
        )?;

        let context = build_recent_dream_context(tmp.path()).map_err(ctx("build context"))?;
        assert!(context.contains("offener Faden: sichere Transkripte"));
        assert!(!context.contains("DIESER TRAUM DARF NICHT ZURUECK IN DEN PROMPT"));
        Ok(())
    }

    #[test]
    fn dream_context_ignores_an_entire_personal_thread_even_without_a_receipt() -> TestResult {
        use harw_protocol::{
            items::{ContentPart, UserMessageItem},
            uia::personal_author_item_id,
        };
        use harw_types::ContentDigest;

        let tmp = tempfile::tempdir().map_err(ctx("profile directory"))?;
        let named = tmp
            .path()
            .join("session-host/remote/personal-uia/instances/fixture/transcripts");
        fs::create_dir_all(&named).map_err(ctx("private transcript directory"))?;
        let mut config = ResolvedConfig::default();
        config.harness.session.store_dir =
            "session-host/remote/personal-uia/instances/fixture/transcripts".to_owned();
        let selected = transcript_root_for_profile(tmp.path(), &config);
        assert_eq!(selected, named);
        let personal = SessionId::from_str("personal-canonical-session");
        let thread = ThreadRef::from_str(personal.as_str());
        // Accidental imports may mix records. A receipt can be absent while
        // composing or after an interrupted turn.
        append_user_transcript_item(&named, &personal, thread.clone(), 0, "private earlier item")?;
        let id = personal_author_item_id(ContentDigest::of(b"fixture scoped author"))
            .map_err(ctx("canonical author ID"))?;
        let item = TurnItem::UserMessage(UserMessageItem {
            id,
            content: vec![ContentPart::Text {
                text: "private incomplete item".to_owned(),
            }],
            files: Vec::new(),
            file_context: String::new(),
        });
        let record = harw_session_store::TranscriptRecord::new(
            personal,
            thread,
            1,
            Timestamp::now(),
            RecordKind::Item,
            serde_json::to_value(item).map_err(ctx("serialize canonical author item"))?,
        );
        TranscriptStore::new(&selected)
            .append(&record)
            .map_err(ctx("append selected item"))?;
        append_user_transcript_item(
            &named,
            &SessionId::from_str("ordinary-session"),
            ThreadRef::from_str("cli:ordinary-session"),
            0,
            "ordinary conversation",
        )?;
        let context = build_recent_dream_context(&selected).map_err(ctx("build context"))?;
        assert!(context.contains("ordinary conversation"));
        assert!(!context.contains("private earlier item"));
        assert!(!context.contains("private incomplete item"));
        Ok(())
    }

    #[test]
    fn dream_context_excludes_a_personal_opening_before_any_user_or_receipt() -> TestResult {
        use harw_protocol::{
            items::{AssistantMessageItem, ContentPart},
            uia::personal_interaction_item_id,
        };
        use harw_types::{ContentDigest, MessagePhase};

        let tmp = tempfile::tempdir().map_err(ctx("profile directory"))?;
        let opening = TurnItem::AssistantMessage(AssistantMessageItem {
            id: personal_interaction_item_id(ContentDigest::of(b"opening occurrence"))
                .map_err(ctx("personal opening ID"))?,
            content: vec![ContentPart::Text {
                text: "private opening".into(),
            }],
            phase: Some(MessagePhase::FinalAnswer),
        });
        let row = harw_session_store::TranscriptRecord::new(
            SessionId::from_str("personal-opening"),
            ThreadRef::from_str("personal-opening"),
            0,
            Timestamp::now(),
            RecordKind::Item,
            serde_json::to_value(opening).map_err(ctx("serialize opening"))?,
        );
        TranscriptStore::new(tmp.path())
            .append(&row)
            .map_err(ctx("append opening"))?;
        append_user_transcript_item(
            tmp.path(),
            &SessionId::from_str("ordinary-session"),
            ThreadRef::from_str("cli:ordinary-session"),
            0,
            "ordinary conversation",
        )?;
        let context = build_recent_dream_context(tmp.path()).map_err(ctx("build context"))?;
        assert!(context.contains("ordinary conversation"));
        assert!(!context.contains("private opening"));
        assert!(!context.contains("personal-opening"));
        Ok(())
    }

    #[test]
    fn dream_context_excludes_a_retained_personal_reply_without_its_user_row() -> TestResult {
        use harw_protocol::{
            items::{ContentPart, UserMessageItem},
            uia::personal_author_item_id,
        };
        use harw_session_store::TranscriptRecord;
        use harw_types::ContentDigest;

        let tmp = tempfile::tempdir().map_err(ctx("profile directory"))?;
        let store = TranscriptStore::new(tmp.path());
        let session = SessionId::from_str("rewritten-conversation");
        let record = |sequence, kind, payload| {
            TranscriptRecord::new(
                session.clone(),
                ThreadRef::from_str(session.as_str()),
                sequence,
                Timestamp::now(),
                kind,
                payload,
            )
        };
        let user = personal_author_item_id(ContentDigest::of(b"scoped author"))
            .map_err(ctx("personal author"))?;
        let text = "personal request";
        let mut history = harw_core::ConversationHistory::new();
        history.push(TurnItem::UserMessage(UserMessageItem {
            id: user.clone(),
            content: vec![ContentPart::Text { text: text.into() }],
            files: Vec::new(),
            file_context: String::new(),
        }));
        let reply = history.push_assistant_text("private reply", None);
        let rows = [
            record(0, RecordKind::Item, serde_json::json!(history.items()[0])),
            record(1, RecordKind::Item, serde_json::json!(history.items()[1])),
            record(
                2,
                RecordKind::Lifecycle,
                serde_json::json!({
                    "marker": "personal_uia_submit_complete",
                    "version": 1,
                    "config_revision": 1,
                    "user_sequence": 0,
                    "user_message": user,
                    "assistant_message": reply,
                    "text_digest": ContentDigest::of(text.as_bytes()),
                }),
            ),
        ];
        store
            .rewrite(&session, &rows)
            .map_err(ctx("complete transcript"))?;
        store
            .rewrite(&session, &rows[1..])
            .map_err(ctx("retained suffix"))?;
        append_user_transcript_item(
            tmp.path(),
            &SessionId::from_str("ordinary-session"),
            ThreadRef::from_str("cli:ordinary-session"),
            0,
            "ordinary conversation",
        )?;
        let context = build_recent_dream_context(tmp.path()).map_err(ctx("build context"))?;
        assert!(context.contains("ordinary conversation"));
        assert!(!context.contains("private reply"));
        assert!(!context.contains(session.as_str()));
        Ok(())
    }

    #[test]
    fn dream_context_ignores_corrupt_unrelated_transcript_without_error_text() -> TestResult {
        let tmp = tempfile::tempdir().map_err(ctx("temp dir"))?;
        let session = SessionId::from_str("healthy-session");
        append_user_transcript_item(
            tmp.path(),
            &session,
            ThreadRef::from_str("cli:healthy-session"),
            0,
            "nur der valide Verlauf",
        )?;
        fs::write(tmp.path().join("unrelated.jsonl"), b"not json\n")
            .map_err(ctx("write unrelated file"))?;

        let context = build_recent_dream_context(tmp.path()).map_err(ctx("build context"))?;
        assert!(context.contains("nur der valide Verlauf"));
        assert!(!context.contains("not json"));
        assert!(!context.contains("CorruptRecord"));
        Ok(())
    }

    #[test]
    fn dream_context_fails_closed_on_limits_and_provenance() -> TestResult {
        let records = tempfile::tempdir().map_err(ctx("temp dir"))?;
        let session = SessionId::from_str("long-session");
        for sequence in 0..=DREAM_CONTEXT_MAX_RECORDS as u64 {
            append_user_transcript_item(
                records.path(),
                &session,
                ThreadRef::from_str("cli:long-session"),
                sequence,
                "bounded",
            )?;
        }
        let oversized = build_recent_dream_context(records.path()).map_err(ctx("dream context"))?;
        assert!(!oversized.contains("bounded"));

        let bytes = tempfile::tempdir().map_err(ctx("temp dir"))?;
        append_user_transcript_item(
            bytes.path(),
            &SessionId::from_str("large-session"),
            ThreadRef::from_str("cli:large-session"),
            0,
            &"x".repeat(DREAM_CONTEXT_MAX_BYTES),
        )?;
        assert!(
            build_recent_dream_context(bytes.path())
                .map_err(ctx("dream context"))?
                .is_empty()
        );

        let provenance = tempfile::tempdir().map_err(ctx("temp dir"))?;
        let expected = SessionId::from_str("expected-session");
        let mismatched = harw_session_store::TranscriptRecord::new(
            SessionId::from_str("other-session"),
            ThreadRef::from_str("cli:other-session"),
            0,
            Timestamp::now(),
            RecordKind::Lifecycle,
            serde_json::json!({ "event": "opened" }),
        );
        fs::write(
            TranscriptStore::new(provenance.path())
                .transcript_path(&expected)
                .map_err(ctx("transcript path"))?,
            mismatched
                .to_jsonl_line()
                .map_err(ctx("render mismatched record"))?,
        )
        .map_err(ctx("write mismatched transcript"))?;
        assert_eq!(
            build_recent_dream_context(provenance.path()),
            Err(DREAM_CONTEXT_SAFETY_VIOLATION.to_owned())
        );
        Ok(())
    }

    #[tokio::test]
    async fn dream_state_store_persists_under_its_thread() -> TestResult {
        let tmp = tempfile::tempdir().map_err(ctx("temp dir"))?;
        let session = dream_session_id("dream-20260718T081500");
        let store = build_dream_state_store(tmp.path());
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("persist this dream turn");
        let item = history
            .items()
            .first()
            .ok_or_else(|| TestError::Unexpected("history has a turn item".into()))?;
        harw_core::StateStore::save_turn(&store, &session, item)
            .await
            .map_err(ctx("persist dream turn"))?;

        let records = TranscriptStore::new(tmp.path())
            .reader(&session)
            .map_err(ctx("open transcript"))?
            .collect::<harw_session_store::SessionStoreResult<Vec<_>>>()
            .map_err(ctx("read transcript"))?;
        assert_eq!(records.len(), 2);
        assert_eq!(
            SessionPurpose::from_opening_record(&records[0]),
            Some(SessionPurpose::Dream)
        );
        assert_eq!(records[1].kind, RecordKind::Item);
        assert_eq!(records[1].sequence, 1);
        assert_eq!(
            records[1].thread,
            ThreadRef::from_str("gateway-dream:dream-20260718T081500")
        );
        Ok(())
    }

    #[test]
    fn transcript_root_follows_the_session_store_dir() {
        let profile = Path::new("/p");
        let mut config = ResolvedConfig::default();
        config.harness.session.store_dir = "   ".to_owned();
        assert_eq!(
            transcript_root_for_profile(profile, &config),
            PathBuf::from("/p/sessions")
        );
        config.harness.session.store_dir = "verlauf".to_owned();
        assert_eq!(
            transcript_root_for_profile(profile, &config),
            PathBuf::from("/p/verlauf")
        );
        config.harness.session.store_dir = "/abs".to_owned();
        assert_eq!(
            transcript_root_for_profile(profile, &config),
            PathBuf::from("/abs")
        );
    }

    #[tokio::test]
    async fn the_launcher_runs_the_shared_core_with_a_provider_turn() -> TestResult {
        let world = World::new()?;
        let profile = world.profile_dir();
        let sessions = world.sessions();
        append_user_transcript_item(
            &sessions,
            &SessionId::from_str("s1"),
            ThreadRef::from_str("cli:s1"),
            0,
            "Bitte an den Deploy denken",
        )?;
        let knowledge = Arc::new(KnowledgeStore::new(&harw_home::knowledge_dir(&profile)));
        let jobs = Arc::new(JobStore::new(&profile));
        let provider: Arc<dyn ModelProvider> = Arc::new(harw_core::EchoModelProvider::new(
            r#"{"summary":"Deploy steht an.","suggestions":[{"kind":"follow_up","text":"Deploy prüfen"}]}"#,
        ));
        let launcher = RuntimeDreamLauncher::for_scope(
            provider,
            Arc::clone(&knowledge),
            Some(Arc::clone(&jobs)),
            sessions.clone(),
            Arc::new(ResolvedConfig::default()),
            DreamScope::Profile { home: world.home.clone(), profile_dir: profile },
        );
        let outcome = launcher
            .launch(DreamTrigger::Manual)
            .await
            .map_err(ctx("launch"))?;
        assert!(outcome.structured, "{outcome:?}");
        assert!(outcome.in_ledger);
        assert_eq!(outcome.data.suggestions.len(), 1);
        let job = jobs
            .get(&harw_job_runtime::WorkId::from_str(&outcome.work_id))
            .map_err(ctx("ledger job"))?;
        assert_eq!(job.job.kind, harw_job_runtime::JobKind::Dream);
        let state = read_scheduler_state(&knowledge).map_err(ctx("state"))?;
        assert_eq!(
            state.last_work_id.as_deref(),
            Some(outcome.work_id.as_str())
        );
        // Der Traum-Turn hat sein eigenes Transkript und taucht im nächsten
        // Kontext nicht auf.
        let next = build_recent_dream_context(&sessions).map_err(ctx("next context"))?;
        assert!(next.contains("Bitte an den Deploy denken"));
        assert!(!next.contains("Deploy steht an."));
        Ok(())
    }

    fn echo_provider() -> Arc<dyn ModelProvider> {
        Arc::new(harw_core::EchoModelProvider::new(
            r#"{"summary":"Beete gießen.","suggestions":[]}"#,
        ))
    }

    /// Hält die Prompts fest, statt ein Modell zu rufen.
    #[derive(Default)]
    struct RecordingReasoner(std::sync::Mutex<Vec<String>>);

    impl DreamReasoner for RecordingReasoner {
        fn reflect<'a>(
            &'a self,
            _label: &'a str,
            prompt: &'a str,
        ) -> DreamFuture<'a, Result<String, String>> {
            Box::pin(async move {
                self.0
                    .lock()
                    .map_err(|_| "poisoned".to_owned())?
                    .push(prompt.to_owned());
                Ok(r#"{"summary":"ok","suggestions":[]}"#.to_owned())
            })
        }
    }

    #[test]
    fn an_empty_scope_builds_the_same_context_and_skipped_sessions_stay_out() -> TestResult {
        let tmp = tempfile::tempdir().map_err(ctx("temp dir"))?;
        for name in ["first", "second"] {
            append_user_transcript_item(
                tmp.path(),
                &SessionId::from_str(name),
                ThreadRef::from_str(format!("cli:{name}")),
                0,
                &format!("Text von {name}"),
            )?;
        }
        let public = build_recent_dream_context(tmp.path()).map_err(ctx("public"))?;
        let private =
            recent_dream_context(tmp.path(), None, &HashSet::new()).map_err(ctx("private"))?;
        assert_eq!(public, private);
        assert!(public.contains("Text von first") && public.contains("Text von second"));

        let skip = HashSet::from([SessionId::from_str("first")]);
        let filtered = recent_dream_context(tmp.path(), None, &skip).map_err(ctx("filtered"))?;
        assert!(!filtered.contains("first"));
        assert!(filtered.contains("Text von second"));
        Ok(())
    }

    #[tokio::test]
    async fn a_profile_dream_skips_readers_and_needs_a_sound_registry() -> TestResult {
        let world = World::new()?;
        let (record, isolated) = world.isolated("garden", Reads::default())?;
        let plain = world.open(&world.folder("plain")?)?;
        let sessions = world.sessions();
        for name in ["reader", "other"] {
            append_user_transcript_item(
                &sessions,
                &SessionId::from_str(name),
                ThreadRef::from_str(format!("cli:{name}")),
                0,
                &format!("Text von {name}"),
            )?;
        }
        let part = isolated.memory.part().ok_or(TestError::Missing("part"))?;
        let part = harw_memory::PartId::parse(part.as_str()).map_err(ctx("part id"))?;
        let reading = plain
            .memory
            .project()
            .ok_or(TestError::Missing("project"))?;
        assert_ne!(reading, &record.id);
        let reading = harw_memory::ProjectId::parse(reading.as_str()).map_err(ctx("project id"))?;
        ProjectPartStore::new(harw_home::project_parts_dir(&world.profile_dir()))
            .record_reader(&part, "reader", &reading)
            .map_err(ctx("record reader"))?;

        let labelled = knowledge_store(&plain).ok_or(TestError::Missing("knowledge"))?;
        let reasoner = Arc::new(RecordingReasoner::default());
        let launcher = RuntimeDreamLauncher::with_reasoner(
            Arc::clone(&reasoner) as Arc<dyn DreamReasoner>,
            Arc::new(labelled),
            Some(Arc::new(JobStore::new(&world.profile_dir()))),
            sessions,
            DreamSettings::from_config(&ResolvedConfig::default()),
        )
        .with_scope(DreamScope::for_context(&plain));
        assert!(launcher.knowledge().write_origin().is_unknown());
        launcher
            .launch(DreamTrigger::Schedule)
            .await
            .map_err(ctx("launch"))?;
        let prompts = reasoner
            .0
            .lock()
            .map_err(|_| TestError::Unexpected("poisoned".into()))?
            .join("\n");
        assert!(prompts.contains("Text von other"));
        assert!(!prompts.contains("Text von reader"));

        let (part_at_read, excluded) = launcher.admit(DreamTrigger::Schedule).map_err(ctx("freeze"))?;
        let frozen = AdmittedDream { host: &launcher, part: part_at_read, excluded };
        assert!(frozen.may_write().is_ok());
        ProjectPartStore::new(harw_home::project_parts_dir(&world.profile_dir()))
            .record_reader(&part, "other", &reading).map_err(ctx("reader changed"))?;
        assert!(frozen.may_write().is_err());
        world.damage_registry()?;
        let before = files(&world.home)?;
        assert!(matches!(
            launcher.launch(DreamTrigger::Manual).await,
            Err(DreamRunError::Failed(_))
        ));
        assert_eq!(files(&world.home)?, before);
        Ok(())
    }

    #[tokio::test]
    async fn a_part_dream_runs_by_hand_only_and_stays_in_the_part() -> TestResult {
        let world = World::new()?;
        let (_, context) = world.isolated("garden", Reads::default())?;
        let part = part_root(&context)?;
        let sessions = world.sessions();
        let launcher = |knowledge: KnowledgeStore, ledger: &Path| {
            RuntimeDreamLauncher::for_scope(
                echo_provider(),
                Arc::new(knowledge),
                Some(Arc::new(JobStore::new(ledger))),
                sessions.clone(),
                Arc::new(ResolvedConfig::default()),
                DreamScope::for_context(&context),
            )
        };
        let own = || knowledge_store(&context).ok_or(TestError::Missing("knowledge"));
        let before = files(&world.home)?;

        // `/dream run` vergleicht diese Wurzel mit dem Speicher des Teils.
        assert_eq!(
            launcher(own()?, &part).knowledge_root(),
            Some(part.join("knowledge"))
        );
        let unscoped = RuntimeDreamLauncher::new(
            echo_provider(),
            Arc::new(own()?),
            None,
            sessions.clone(),
            Arc::new(ResolvedConfig::default()),
        );
        assert_eq!(unscoped.knowledge_root(), None);
        assert!(unscoped.admit(DreamTrigger::Manual).is_err());
        let without_ledger = RuntimeDreamLauncher::for_scope(
            echo_provider(), Arc::new(own()?), None, sessions.clone(),
            Arc::new(ResolvedConfig::default()), DreamScope::for_context(&context),
        );
        assert!(without_ledger.admit(DreamTrigger::Manual).is_err());
        let unlabelled = KnowledgeStore::new(&part.join("knowledge"));
        assert!(launcher(unlabelled, &part).admit(DreamTrigger::Manual).is_err());

        for trigger in [
            DreamTrigger::Idle { idle_minutes: 30 },
            DreamTrigger::Schedule,
        ] {
            assert!(launcher(own()?, &part).launch(trigger).await.is_err());
        }
        let profile = world.profile_dir();
        let foreign = KnowledgeStore::new(&harw_home::knowledge_dir(&profile));
        for refused in [launcher(foreign, &part), launcher(own()?, &profile)] {
            assert!(refused.launch(DreamTrigger::Manual).await.is_err());
        }
        assert_eq!(files(&world.home)?, before, "a refusal writes nothing");

        let session = SessionId::from_str("bound");
        bind_new_session(&context, &sessions, &session)?;
        append_user_transcript_item(
            &sessions,
            &session,
            ThreadRef::from_str("cli:bound"),
            0,
            "Tomaten im Teil",
        )?;
        let route = session_store_part(&context)?.ok_or(TestError::Missing("route"))?;
        let seen = recent_dream_context(&sessions, Some(&route), &HashSet::new())
            .map_err(ctx("part context"))?;
        assert!(seen.contains("Tomaten im Teil"));
        assert!(
            build_recent_dream_context(&sessions)
                .map_err(ctx("profile context"))?
                .is_empty()
        );

        let outcome = launcher(own()?, &part)
            .launch(DreamTrigger::Manual)
            .await
            .map_err(ctx("launch"))?;
        assert!(outcome.report_path.starts_with(part.join("knowledge")));
        let transcript = format!("{}.jsonl", outcome.work_id);
        assert!(!sessions.join(&transcript).exists());
        assert!(
            sessions
                .join(".isolated")
                .join(route.as_str())
                .join(&transcript)
                .is_file()
        );
        Ok(())
    }

    /// A deterministic provider used only to check the real scoped reasoner,
    /// transcript boundary, review-gated write, and durable readback. This is
    /// not an embedded text model or a replacement for DreamReflection.
    struct ScopedReviewModel(std::sync::atomic::AtomicUsize);
    impl ModelProvider for ScopedReviewModel {
        fn respond<'a>(&'a self, request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            Box::pin(async move {
                let prompt = serde_json::to_string(request.history.items())
                    .map_err(|_| harw_core::ModelError::RequestFailed("fixture history".into()))?;
                if !request.tools.is_empty()
                    || !prompt.contains("SCOPED_SOURCE_17")
                    || prompt.contains("FOREIGN_DECOY_19")
                    || prompt.contains("OLD_DREAM_23")
                {
                    return Err(harw_core::ModelError::RequestFailed(
                        "scope boundary".into(),
                    ));
                }
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(harw_core::ModelResponse::text(
                    r#"{"summary":"SCOPED_SOURCE_17 is reviewable.","suggestions":[{"kind":"topic","target":"topic/scoped-review-fence","text":"Review SCOPED_SOURCE_17 before promotion."}]}"#,
                ))
            })
        }
    }

    #[tokio::test]
    async fn scoped_dream_report_reopens_without_cross_part_or_auto_promotion() -> TestResult {
        use harw_knowledge::dream::{DreamSuggestionStatus, read_report_data};
        let world = World::new()?;
        let (_, own) = world.isolated("native-primary", Reads::default())?;
        let (_, foreign) = world.isolated("native-decoy", Reads::default())?;
        let part = part_root(&own)?;
        let foreign_part = part_root(&foreign)?;
        assert_ne!(part, foreign_part);
        let sessions = world.sessions();
        for (context, session, text) in [
            (
                &own,
                "native-own",
                "SCOPED_SOURCE_17: update a reviewable topic",
            ),
            (
                &foreign,
                "native-foreign",
                "FOREIGN_DECOY_19: contradictory observation",
            ),
        ] {
            let id = SessionId::from_str(session);
            bind_new_session(context, &sessions, &id)?;
            append_user_transcript_item(
                &sessions,
                &id,
                ThreadRef::from_str("cli:same-display-name"),
                0,
                text,
            )?;
        }
        let old = dream_session_id("dream-20260718T081500");
        bind_new_session(&own, &sessions, &old)?;
        append_user_transcript_item(
            &sessions,
            &old,
            dream_thread_for_session(&old),
            0,
            "OLD_DREAM_23 must never feed a later dream",
        )?;
        let source_root = knowledge_store(&own).ok_or(TestError::Missing("own knowledge"))?;
        let topic = source_root.topic_path("scoped-review-fence");
        assert!(!topic.exists());
        let decoy_before = files(&foreign_part)?;
        let provider = Arc::new(ScopedReviewModel(std::sync::atomic::AtomicUsize::new(0)));
        let launcher = RuntimeDreamLauncher::for_scope(
            provider.clone() as Arc<dyn ModelProvider>,
            Arc::new(source_root),
            Some(Arc::new(JobStore::new(&part))),
            sessions.clone(),
            Arc::new(ResolvedConfig::default()),
            DreamScope::for_context(&own),
        );
        let result = launcher
            .launch(DreamTrigger::Manual)
            .await
            .map_err(ctx("launch scoped dream"))?;
        assert!(result.structured && result.in_ledger);
        assert_eq!(result.data.suggestions.len(), 1);
        assert_eq!(
            result.data.suggestions[0].status,
            DreamSuggestionStatus::Pending
        );
        assert_eq!(
            result.data.suggestions[0].target.as_deref(),
            Some("topic/scoped-review-fence")
        );
        assert!(result.report_path.starts_with(part.join("knowledge")));
        assert!(
            !topic.exists(),
            "pending review must not silently promote a topic"
        );
        assert_eq!(
            files(&foreign_part)?,
            decoy_before,
            "other part was not changed"
        );
        let called = provider.0.load(std::sync::atomic::Ordering::SeqCst);
        assert!(called > 0);
        drop(launcher);
        drop(own);
        // Reopen the same real part and durable stores. No provider call on readback.
        let reopened = world.open(&world.folder("native-primary")?)?;
        let own_store =
            knowledge_store(&reopened).ok_or(TestError::Missing("reopened knowledge"))?;
        let date = result.data.report_date();
        let report = read_report_data(&own_store, &date, &result.work_id)
            .map_err(ctx("reread report"))?
            .ok_or(TestError::Missing("durable report"))?;
        assert_eq!(report, result.data);
        let ledger = JobStore::new(&part);
        assert_eq!(
            ledger
                .get(&harw_job_runtime::WorkId::from_str(&result.work_id))
                .map_err(ctx("read dream ledger"))?
                .job
                .state,
            harw_job_runtime::JobState::Completed
        );
        assert_eq!(
            read_scheduler_state(&own_store)
                .map_err(ctx("read scheduler"))?
                .last_work_id
                .as_deref(),
            Some(result.work_id.as_str())
        );
        assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), called);
        assert!(!topic.exists());
        let decoy_store =
            knowledge_store(&foreign).ok_or(TestError::Missing("foreign knowledge"))?;
        assert!(
            read_report_data(&decoy_store, &date, &result.work_id)
                .map_err(ctx("foreign readback"))?
                .is_none()
        );
        // A completely separate state root with the same project label cannot
        // retrieve this report. The same compiled runtime code is used for both.
        let other_world = World::new()?;
        let (_, other) = other_world.isolated("native-primary", Reads::default())?;
        let other_store =
            knowledge_store(&other).ok_or(TestError::Missing("other root knowledge"))?;
        assert!(
            read_report_data(&other_store, &date, &result.work_id)
                .map_err(ctx("other root readback"))?
                .is_none()
        );
        assert_eq!(provider.0.load(std::sync::atomic::Ordering::SeqCst), called);
        Ok(())
    }

    /// Dateien unter dem Teil, mit Inhalt.
    type Snapshot = Vec<(PathBuf, Vec<u8>)>;

    /// Löscht das isolierte Projekt, während es die Antwort `turn` gibt, und
    /// hält fest, was dann im Teil liegt. Davor antwortet es in Prosa, was
    /// jeweils einen Reparatur-Turn auslöst.
    struct DeletingModel {
        world: Arc<World>,
        record: harw_home::ProjectRecord,
        part: PathBuf,
        turn: usize,
        turns: std::sync::atomic::AtomicUsize,
        left: Arc<std::sync::Mutex<Option<Snapshot>>>,
    }

    impl ModelProvider for DeletingModel {
        fn respond<'a>(&'a self, _request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            Box::pin(async move {
                let failed =
                    |error: TestError| harw_core::ModelError::RequestFailed(error.to_string());
                let turn = self
                    .turns
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1;
                if turn < self.turn {
                    return Ok(harw_core::ModelResponse::text("nur Prosa"));
                }
                self.world.delete(&self.record).map_err(failed)?;
                let files = files(&self.part).map_err(failed)?;
                *self
                    .left
                    .lock()
                    .map_err(|_| failed(TestError::Unexpected("poisoned".into())))? = Some(files);
                Ok(harw_core::ModelResponse::text(
                    r#"{"summary":"zu spät","suggestions":[]}"#,
                ))
            })
        }
    }

    #[tokio::test]
    async fn a_part_deleted_during_any_turn_gets_nothing_more() -> TestResult {
        for turn in [1, 2] {
            let world = Arc::new(World::new()?);
            let (record, context) = world.isolated("garden", Reads::default())?;
            let part = part_root(&context)?;
            let own = knowledge_store(&context).ok_or(TestError::Missing("knowledge"))?;
            let left = Arc::new(std::sync::Mutex::new(None));
            let launcher = RuntimeDreamLauncher::for_scope(
                Arc::new(DeletingModel {
                    world: Arc::clone(&world),
                    record,
                    part: part.clone(),
                    turn,
                    turns: std::sync::atomic::AtomicUsize::new(0),
                    left: Arc::clone(&left),
                }),
                Arc::new(own),
                Some(Arc::new(JobStore::new(&part))),
                world.sessions(),
                Arc::new(ResolvedConfig::default()),
                DreamScope::for_context(&context),
            );

            let result = launcher.launch(DreamTrigger::Manual).await;
            let Err(DreamRunError::Failed(reason)) = result else {
                return Err(TestError::Missing("refusal after the deletion"));
            };
            let Err(changed) = recheck(&context) else {
                return Err(TestError::Missing("deleted project"));
            };
            assert!(reason.contains(&changed.to_string()), "{turn}: {reason}");
            let left = left
                .lock()
                .map_err(|_| TestError::Unexpected("poisoned".into()))?
                .take()
                .ok_or(TestError::Missing("deletion during the turn"))?;
            // Weder Bericht noch Zustand noch Ledger-Eintrag kam hinzu.
            assert!(files(&part)? == left, "turn {turn} left a further trace");
        }
        Ok(())
    }
    #[tokio::test]
    async fn live_dream_job_cancellation_reaches_actual_provider_turn()->TestResult {
        use std::sync::atomic::{AtomicBool,AtomicUsize,Ordering};
        use harw_core::cancel::CancelToken;
        struct Blocking {
            started:tokio::sync::Notify,
            calls:AtomicUsize,
            cancelled_on_drop:AtomicBool,
        }
        struct ObserveDrop<'a> { token:CancelToken, flag:&'a AtomicBool }
        impl Drop for ObserveDrop<'_> {
            fn drop(&mut self) { self.flag.store(self.token.is_cancelled(),Ordering::Release); }
        }
        impl ModelProvider for Blocking {
            fn respond<'a>(&'a self,request:harw_core::ModelRequest)->harw_core::ModelFuture<'a> {
                Box::pin(async move {
                    self.calls.fetch_add(1,Ordering::SeqCst);
                    let token=request.cancel.ok_or_else(||harw_core::ModelError::RequestFailed("missing cancel token".into()))?;
                    let _observe=ObserveDrop { token,flag:&self.cancelled_on_drop };
                    self.started.notify_one();
                    std::future::pending::<Result<harw_core::ModelResponse,harw_core::ModelError>>().await
                })
            }
        }
        let root=tempfile::tempdir().map_err(ctx("fixture root"))?;
        let jobs=JobStore::new(&root.path().join("jobs-base"));
        let knowledge=KnowledgeStore::new(&root.path().join("knowledge"));
        let provider=Arc::new(Blocking { started:tokio::sync::Notify::new(),
            calls:AtomicUsize::new(0),cancelled_on_drop:AtomicBool::new(false) });
        let reasoner=ProviderDreamReasoner::new(provider.clone(),root.path().join("sessions"),
            Arc::new(ResolvedConfig::default()));
        let settings=DreamSettings { max_wall:std::time::Duration::from_secs(10),..DreamSettings::default() };
        let request=DreamRunRequest { knowledge:&knowledge,jobs:Some(&jobs),transcript_context:"",
            settings:&settings,trigger:DreamTrigger::Manual,now:Timestamp::now() };
        let stop=async {
            provider.started.notified().await;
            let state=harw_knowledge::dream::read_scheduler_state(&knowledge).map_err(ctx("running state"))?;
            let marker=state.running.ok_or(TestError::Missing("admitted dream"))?;
            let id=harw_types::WorkId::from_str(&marker.work_id);
            jobs.cancel(&id,&harw_session_store::CancelRequest {
                cancelled_by:harw_types::ApprovalActor::Operator { id:"fixture".into() },
                cancelled_at:Timestamp::now(),reason:"stop admitted dream".into(),
            }).map_err(ctx("cancel actual job"))?;
            Ok::<_,TestError>(id)
        };
        let (outcome,stopped)=tokio::time::timeout(std::time::Duration::from_secs(4),async {
            tokio::join!(run_dream(&reasoner,request),stop)
        }).await.map_err(ctx("provider cancellation drains"))?;
        assert!(outcome.is_err());
        assert!(provider.cancelled_on_drop.load(Ordering::Acquire));
        assert_eq!(provider.calls.load(Ordering::SeqCst),1);
        let row=jobs.get(&stopped?).map_err(ctx("terminal job"))?;
        assert_eq!(row.job.state,harw_job_core::JobState::Cancelled);
        assert!(harw_knowledge::dream::read_scheduler_state(&knowledge).map_err(ctx("scheduler"))?.last_report_id.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn local_dream_feedback_owner_reserves_actual_isolated_job_and_exact_cohort()->TestResult {
        use harw_memory::{Fact,FactStore,FactScope,FactType,
            facts::{FactTerms,Sensitivity},feedback::{FeedbackTracker,DeliveredFact,DeliveredScope}};
        use harw_types::{ContentDigest,ItemId,TurnId};
        use std::sync::atomic::{AtomicUsize,Ordering};
        struct Probe { product:LocalDreamFeedbackProduct,limits:DreamFeedbackLimits,calls:AtomicUsize }
        impl LocalDreamFeedbackObserver for Probe {
            fn product(&self)->LocalDreamFeedbackProduct { self.product }
            fn limits(&self)->DreamFeedbackLimits { self.limits }
            fn observe<'a>(&'a self,source:&'a DreamFeedbackJob<'_>)->DreamFuture<'a,Result<(),String>> {
                Box::pin(async move {
                    assert!(source.current());
                    assert!(source.product()==self.product);
                    let mut reservation=source.reserve(self.limits).map_err(|why|format!("{why:?}"))?;
                    assert_eq!(reservation.input().coverage(),&[1,1,0,0,0,0,0]);
                    assert_eq!(reservation.input().categories()[1],[1,1,0,0,0,0]);
                    assert!(reservation.input().file_present());
                    let serialized=serde_json::to_string(reservation.input()).map_err(|e|e.to_string())?;
                    assert!(!serialized.contains("DO_NOT_SEND")&&!serialized.contains("private-dream-feedback"));
                    assert!(matches!(source.reserve(self.limits),Err(DreamComputeRefusal::Busy)));
                    let lease=reservation.take_compute().ok_or("physical slot missing")?;
                    let lease=tokio::task::spawn_blocking(move || {
                        assert!(lease.is_live());
                        // A synthetic no-inference worker tests only the
                        // actual admission, transfer, return and slot fence.
                        lease
                    }).await.map_err(|_|"fixture worker failed")?;
                    assert!(reservation.accepts(&lease));
                    assert!(matches!(source.reserve(self.limits),Err(DreamComputeRefusal::Busy)));
                    drop(lease);
                    drop(reservation);
                    self.calls.fetch_add(1,Ordering::SeqCst);
                    Ok(())
                })
            }
        }
        let world=World::new()?;
        let (_,own)=world.isolated("dream-feedback-fixture",Reads::default())?;
        prepare_project_home(&own)?;
        let part=part_root(&own)?;
        let sessions=world.sessions();
        let root=own.project_home.memories_dir();
        let origin=crate::project_memory::fact_label(&crate::project_memory::write_origin(&own))
            .ok_or(TestError::Missing("feedback origin"))?;
        let facts=Arc::new(FactStore::open(&root,FactScope::Project).map_err(ctx("fact store"))?.with_origin(origin));
        let fact=Fact { name:"private-dream-feedback".into(),description:"DO_NOT_SEND_DESCRIPTION".into(),
            body:"DO_NOT_SEND_BODY".into(),fact_type:FactType::Decision,scope:FactScope::Project,
            created:time::OffsetDateTime::UNIX_EPOCH,updated:time::OffsetDateTime::UNIX_EPOCH,
            confidence:0.6,sources:vec![],tags:vec![] };
        facts.write_with_terms(&fact,FactTerms { sensitivity:Sensitivity::Normal,valid_until:None })
            .map_err(ctx("fixture fact"))?;
        let revision=ContentDigest::of(&std::fs::read(facts.path_for(&fact.name).map_err(ctx("fact path"))?)
            .map_err(ctx("exact bytes"))?);
        let tracker=FeedbackTracker::new(Some(facts),None).with_revision_access(||true);
        let turn=TurnId::new();let round=ItemId::new();
        tracker.begin_response("fixture",&turn,&round);
        assert!(tracker.note_response_delivery("fixture",&turn,&round,&[DeliveredFact {
            scope:DeliveredScope::Project,name:fact.name,description:fact.description,revision:Some(revision),
        }]));
        let knowledge=knowledge_store(&own).ok_or(TestError::Missing("own knowledge"))?;
        let reasoner=Arc::new(RecordingReasoner::default());
        let jobs=Arc::new(JobStore::new(&part));
        let launcher=RuntimeDreamLauncher::with_reasoner(reasoner.clone(),Arc::new(knowledge),
            Some(Arc::clone(&jobs)),sessions,DreamSettings::default()).with_scope(DreamScope::for_context(&own));
        let scope=launcher.local_feedback_scope().ok_or(TestError::Missing("feedback policy scope"))?;
        let product=LocalDreamFeedbackProduct { owner:ContentDigest::of(b"owner"),
            release:ContentDigest::of(b"release"),partition:ContentDigest::of(b"partition") };
        let limits=DreamFeedbackLimits { slots:1,max_millis:5000,max_rows:4 };
        let observer=Arc::new(Probe { product,limits,calls:AtomicUsize::new(0) });
        let policy=LocalDreamFeedbackPolicy { scope,product,slots:1,max_millis:5000,max_rows:4,
            requirement:DreamFeedbackRequirement::Required };
        let launcher=launcher.with_local_feedback_observer(policy,observer.clone()).map_err(ctx("install observer"))?;
        assert!(launcher.launch(DreamTrigger::Schedule).await.is_err());
        assert_eq!(observer.calls.load(Ordering::SeqCst),0);
        let result=launcher.launch(DreamTrigger::Manual).await.map_err(ctx("manual actual Dream"))?;
        assert_eq!(observer.calls.load(Ordering::SeqCst),1);
        let row=jobs.get(&harw_types::WorkId::from_str(&result.work_id)).map_err(ctx("actual job"))?;
        assert_eq!(row.job.state,harw_job_core::JobState::Completed);
        assert!(row.input["local_observation"].is_string());
        assert!(!reasoner.0.lock().map_err(|_|TestError::Unexpected("reasoner lock".into()))?.join("\n").contains("DO_NOT_SEND"));
        launcher.revoke_local_feedback_observer();
        assert!(launcher.launch(DreamTrigger::Manual).await.is_err());
        assert_eq!(observer.calls.load(Ordering::SeqCst),1);
        Ok(())
    }


    #[cfg(unix)]
    #[tokio::test]
    async fn local_diary_owner_uses_actual_job_and_requires_returned_lease()->TestResult {
        use harw_knowledge::{AgentId,AgentRoleRef,VisibilityScope};
        use harw_knowledge::diary::{DiaryEntry,DiaryTrigger,append};
        use harw_types::ContentDigest;
        use std::sync::atomic::{AtomicBool,AtomicUsize,Ordering};
        struct Probe { product:LocalDiaryProduct, limits:DiaryObservationLimits,
            calls:AtomicUsize, skip:AtomicBool }
        impl LocalDiaryObserver for Probe {
            fn product(&self)->LocalDiaryProduct { self.product }
            fn limits(&self)->DiaryObservationLimits { self.limits }
            fn observe<'a>(&'a self,source:&'a DreamDiaryJob<'_>)->DreamFuture<'a,Result<(),String>> {
                Box::pin(async move {
                    self.calls.fetch_add(1,Ordering::SeqCst);
                    if self.skip.load(Ordering::Acquire) { return Ok(()); }
                    let mut reservation=source.reserve(self.limits)?;
                    assert_eq!(reservation.input().rows(),1);
                    assert_eq!(reservation.input().triggers(),&[1,0,0,0]);
                    assert_eq!(reservation.input().gaps(),&[0;5]);
                    assert!(source.reserve(self.limits).is_err());
                    let lease=reservation.take_compute().ok_or("physical slot missing")?;
                    let lease=tokio::task::spawn_blocking(move || {
                        assert!(lease.is_live());
                        lease // no model inference in this source/lease fixture
                    }).await.map_err(|_|"fixture worker failed")?;
                    assert!(reservation.accepts(&lease));
                    reservation.finish(lease)?;
                    Ok(())
                })
            }
        }
        let world=World::new()?;
        let (_,own)=world.isolated("diary-density-fixture",Reads::default())?;
        prepare_project_home(&own)?;
        let part=part_root(&own)?;
        let knowledge=knowledge_store(&own).ok_or(TestError::Missing("own knowledge"))?;
        let agent=AgentId::new("source-agent");
        let reader=AgentRoleRef::new("local-diary-review");
        let at:Timestamp="2026-12-29T00:00:00Z".parse().map_err(ctx("fixture timestamp"))?;
        append(&knowledge,&DiaryEntry { agent_id:agent.clone(),recorded_at:at,
            trigger:DiaryTrigger::EndOfSession,
            visibility:VisibilityScope::ExplicitlyGranted(vec![reader.clone()]),
            body:"SYNTHETIC_DIARY_DO_NOT_SEND".into() }).map_err(ctx("actual Diary append"))?;
        let reasoner=Arc::new(RecordingReasoner::default());
        let jobs=Arc::new(JobStore::new(&part));
        let launcher=RuntimeDreamLauncher::with_reasoner(reasoner.clone(),Arc::new(knowledge),
            Some(Arc::clone(&jobs)),world.sessions(),DreamSettings::default())
            .with_scope(DreamScope::for_context(&own));
        let scope=launcher.local_feedback_scope().ok_or(TestError::Missing("diary scope"))?;
        let product=LocalDiaryProduct {owner:ContentDigest::of(b"diary-owner"),
            release:ContentDigest::of(b"diary-release"),partition:ContentDigest::of(b"diary-partition")};
        let limits=DiaryObservationLimits {slots:1,max_millis:5000,max_rows:8,max_bytes_per_file:65536};
        let probe=Arc::new(Probe { product,limits,calls:AtomicUsize::new(0),skip:AtomicBool::new(false) });
        let launcher=launcher.with_local_diary_observer(LocalDiaryPolicy {
            scope,product,agent,date:"2026-12-29".into(),reader,limits,
            requirement:DiaryObservationRequirement::Required,
        },probe.clone()).map_err(ctx("install Diary owner"))?;
        assert!(launcher.launch(DreamTrigger::Schedule).await.is_err());
        assert_eq!(probe.calls.load(Ordering::SeqCst),0);
        let outcome=launcher.launch(DreamTrigger::Manual).await.map_err(ctx("actual Diary Dream"))?;
        let row=jobs.get(&harw_types::WorkId::from_str(&outcome.work_id)).map_err(ctx("actual job"))?;
        assert_eq!(row.job.state,harw_job_core::JobState::Completed);
        assert!(row.input["local_observation"].is_string());
        assert_eq!(probe.calls.load(Ordering::SeqCst),1);
        assert!(!reasoner.0.lock().map_err(|_|TestError::Unexpected("reasoner lock".into()))?
            .join("\n").contains("SYNTHETIC_DIARY_DO_NOT_SEND"));
        probe.skip.store(true,Ordering::Release);
        assert!(launcher.launch(DreamTrigger::Manual).await.is_err());
        assert_eq!(probe.calls.load(Ordering::SeqCst),2);
        launcher.revoke_local_diary_observer();
        assert!(launcher.launch(DreamTrigger::Manual).await.is_err());
        assert_eq!(probe.calls.load(Ordering::SeqCst),2);
        Ok(())
    }

}
