//! Runtime-Ableitung für den durablen Job-Worker (W2d-1 Welle A, Agent A3;
//! W2d-2 J1, Plan D3b).
//!
//! # Zweck
//! Eine Stelle, an der der Job-Worker Identität, Sandbox und Runtime-Montage
//! eines Jobs aus der gemeinsamen Runtime (`harw-runtime`) ableitet, statt sie
//! in `job_worker.rs` selbst zusammenzusetzen. Vertrag:
//! `docs/design/runtime-contracts.md` §principal und §runtime-spec (Zeilen
//! `JobPrompt` / `JobPlanNode`), `docs/design/runtime-contracts.md` §1.3.
//!
//! # Verantwortung
//! - [`JobEntry`]: welche Art Job läuft (Prompt oder Plan-Knoten) und die
//!   Abbildung auf [`EntryKind`].
//! - [`job_principal`]: der Principal eines Jobs, gebaut an der
//!   vertrauenswürdigen Eingangsgrenze `JobWorker`.
//! - [`job_sandbox`]: die Wurzel-Sandbox eines Jobs — nur über
//!   [`root_sandbox`] bzw. [`plan_node_sandbox`], also nie weiter als die
//!   Profiltabelle. Der Worker nutzt sie als *Prüfung* der Plan-Knoten-Ableitung.
//! - [`JobAssemblyInputs`] / [`job_assembly`]: die Runtime-Montage eines Jobs
//!   direkt über [`RuntimeAssembly::builder`] — mit fester Wurzel-Session-id
//!   und optionaler [`RuntimeNarrowing`] (Plan-Knoten).
//! - [`ledger_memory`]: zu welchem Gedächtnis der Job-Speicher eines Jobs
//!   gehört. Allein der Speicher bestimmt den Teil eines isolierten Projekts,
//!   nie eine Job-Eingabe.
//! - [`configured_principal_ids`]: der Worker prüft, ob der
//!   Einreicher eines Jobs noch ein *aktuell konfigurierter* MCP-Principal ist.
//!
//! # Nebenläufigkeit
//! Alle Funktionen sind synchron und zustandslos; geteilte Speicher werden als
//! `Arc` hereingereicht und nur weitergegeben. [`job_assembly`] liest
//! Konfiguration und Projekt vom Dateisystem.
//!
//! # Fehler
//! Fehler erscheinen als `String`; Sandbox- und Montagefehler sind die
//! `Display`-Form von `harw_runtime::RuntimeError`.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_authority::SandboxSpec;
use harw_config::ResolvedConfig;
use harw_core::{ModelProvider, StateStore};
use harw_home::{
    MemoryRequest, PartId, ProjectMemoryState, ProjectRecord, ProjectRegistry, RegistryState,
    ResolvedHomeContext, SessionBinding, UiaPrincipal, active_profile_name, discover_project,
    profile_dir, project_parts_dir,
};
use harw_job_runtime::StoredJob;
use harw_ops::memory_job::{JobMemory, JobMemoryError};
use harw_plan::PlanNodeKind;
use harw_registry_defaults::embedded_agents::builtin_agent_definitions;
use harw_runtime::contributors::AssemblyContributor;
use harw_runtime::{
    EntryKind, ModelSource, RuntimeAssembly, RuntimeAssemblyBuilder, RuntimeNarrowing,
    RuntimeStores, ledger_matches, plan_node_sandbox, resolve_home_context, root_sandbox,
};
use harw_session_store::{JobStore, session_part};
use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind, SessionId};

/// Art eines durablen Jobs aus Sicht der Runtime.
///
/// # Description
/// `Prompt` ist ein MCP-eingereichter Prompt-Job (Profil `JobPrompt`: keine
/// Rechte, keine Werkzeuge). `PlanNode` ist ein Plan-Knoten-Job (Profil
/// `JobPlanNode`: höchstens `{Read, Write}`); `may_write` ist das Ergebnis der
/// Vertragsableitung im Worker (`derive_plan_node_sandbox`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobEntry {
    /// Prompt-Job ohne Werkzeuge und ohne Rechte.
    Prompt,
    /// Plan-Knoten-Job.
    PlanNode {
        /// Art des Plan-Knotens.
        kind: PlanNodeKind,
        /// Ob der Knotenvertrag Schreibrecht trägt.
        may_write: bool,
    },
}

impl JobEntry {
    /// Bildet die Job-Art auf den Runtime-Einstieg ab (docs/design/runtime-contracts.md §runtime-spec).
    ///
    /// # Returns
    /// `Prompt` → [`EntryKind::JobPrompt`], `PlanNode` → [`EntryKind::JobPlanNode`].
    #[must_use]
    pub(crate) fn entry_kind(self) -> EntryKind {
        match self {
            JobEntry::Prompt => EntryKind::JobPrompt,
            JobEntry::PlanNode { .. } => EntryKind::JobPlanNode,
        }
    }
}

/// Baut den Principal eines Jobs an der Eingangsgrenze des Job-Workers.
///
/// # Description
/// `Channel` × `JobWorker` × `Observer` (docs/design/runtime-contracts.md §principal, R7). Die
/// Kennung ist die id des authentifizierten Einreichers aus dem gespeicherten
/// Job-Scope, nie ein Wert aus der Job-Eingabe. Auf `JobWorker` liefert
/// [`Principal::approval_actor`] bewusst `None`: ein Job beantwortet keine
/// Freigaben selbst.
///
/// Der Tier ist auf `Observer` gesetzt, nicht weil ein Job nur lesen dürfte,
/// sondern weil er auf `JobWorker`-Einstiegen (`EntryKind::JobPrompt`,
/// `EntryKind::JobPlanNode`) wirkungslos ist: keiner der beiden Bau-Pfade ruft
/// `harw_runtime::permissions_for_tier`, das nur der Web-Einstieg nutzt
/// (`harw-cli/src/runtime_web.rs`), und `RuntimeAssembly::build` liest
/// `principal.tier()` an keiner Stelle. Rechte kommen für Job-Einstiege
/// ausschließlich aus der Profiltabelle bzw. `RuntimeNarrowing::permissions`
/// (R0-F). Der niedrigste Tier macht die Absicht sichtbar: ein Job-Principal
/// trägt selbst keine Mutationsbefugnis, die Mutation kommt aus der
/// Vertragsableitung.
///
/// # Arguments
/// - `submitter_id`: Operator-id des Einreichers (`ApprovalActor::Operator { id }`).
#[must_use]
pub(crate) fn job_principal(submitter_id: &str) -> Principal {
    Principal::trusted_ingress(
        PrincipalKind::Channel,
        submitter_id,
        IngressSurface::JobWorker,
        PermissionTier::Observer,
    )
}

/// Baut die Wurzel-Sandbox eines Jobs (docs/design/runtime-contracts.md §runtime-spec).
///
/// # Description
/// `Prompt` → [`root_sandbox`] mit [`EntryKind::JobPrompt`] (leere Rechte);
/// `PlanNode` → [`plan_node_sandbox`], das auf `{Read}` bzw. `{Read, Write}`
/// schneidet. `ExecuteProcess` und Netz entstehen auf keinem Weg.
///
/// # Arguments
/// - `entry`: Job-Art.
/// - `project_root`: Wurzel des Projekts (muss ein existierendes Verzeichnis sein).
///
/// # Errors
/// Die `Display`-Form von `RuntimeError::Sandbox`, wenn `project_root` nicht
/// kanonisierbar ist, kein Verzeichnis ist oder die Registrierung scheitert.
pub(crate) fn job_sandbox(entry: JobEntry, project_root: &Path) -> Result<SandboxSpec, String> {
    match entry {
        JobEntry::Prompt => root_sandbox(EntryKind::JobPrompt, project_root),
        JobEntry::PlanNode { kind, may_write } => plan_node_sandbox(kind, may_write, project_root),
    }
    .map_err(|error| error.to_string())
}

/// Einziger Text, mit dem ein Job eines isolierten Projekts abgelehnt wird; er
/// nennt weder den Teil noch einen Pfad.
pub(crate) const PART_UNAVAILABLE: &str = "the isolated project of this job is not available";

/// Ersetzt einen Fehlertext, der den Teil nennen würde.
const PART_WITHHELD: &str = "details withheld for an isolated project";

/// Das Projekt des Arbeitsverzeichnisses hat einen eigenen Job-Speicher.
const PROFILE_LEDGER_REFUSED: &str =
    "a job of the profile cannot run in a project with its own memory";

/// Das Gedächtnis eines isolierten Projekts, dessen Teil den Job-Speicher trägt.
#[derive(Clone)]
pub(crate) struct PartMemory {
    /// Der aufgelöste Kontext; sein Zustand ist immer
    /// [`ProjectMemoryState::Isolated`].
    pub(crate) context: Arc<ResolvedHomeContext>,
    /// Die Identität, der der Teil gehört.
    pub(crate) principal: UiaPrincipal,
}

/// Wem ein Job-Speicher gehört.
pub(crate) enum LedgerMemory {
    /// Dem Profil, oder einem Verzeichnis außerhalb jedes Teils.
    Profile,
    /// Dem Teil eines isolierten Projekts.
    Part(PartMemory),
}

// Verzeichnis des Job-Speichers, wie genannt und aufgelöst.
fn ledger_roots(jobs: &JobStore) -> Vec<PathBuf> {
    jobs.root().parent().map(roots_of).unwrap_or_default()
}

fn roots_of(root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![root.to_path_buf()];
    roots.extend(std::fs::canonicalize(root));
    roots
}

// Ob `root` direkt in einem Verzeichnis liegt, das wie das der Teile heißt.
fn looks_like_part(root: &Path) -> bool {
    let parts = project_parts_dir(Path::new(""));
    root.parent()
        .and_then(Path::file_name)
        .is_some_and(|name| Some(name) == parts.file_name())
}

/// Ob `jobs` dem Ort nach zu einem Teil gehört, ohne ihn zu prüfen.
///
/// Trifft auch auf Teile eines anderen Profils oder einer gehosteten Instanz
/// zu; ob der Speicher benutzt werden darf, sagt nur [`ledger_memory`].
pub(crate) fn is_part_ledger(jobs: &JobStore) -> bool {
    ledger_roots(jobs).iter().any(|root| looks_like_part(root))
}

/// `error` als Text für Log und Job-Ausgang. Speicherfehler nennen Pfade, und
/// im Speicher eines Teils nennt ein Pfad den Teil.
pub(crate) fn withhold_part(jobs: &JobStore, error: impl Display) -> String {
    withhold_part_at(jobs.root().parent().unwrap_or(jobs.root()), error)
}

/// Wie [`withhold_part`] für den Fehler eines anderen Speichers; `root` ist das
/// Verzeichnis des Teils oder des Profils, in dem er liegt.
///
/// Auch der Name des Verzeichnisses der Teile zählt: in einem gekürzten Text
/// steht dahinter womöglich nur der Anfang der Kennung.
pub(crate) fn withhold_part_at(root: &Path, error: impl Display) -> String {
    let text = error.to_string();
    let names_part = roots_of(root)
        .iter()
        .filter(|root| looks_like_part(root))
        .flat_map(|root| [root.file_name(), root.parent().and_then(Path::file_name)])
        .filter_map(|name| name?.to_str())
        .any(|name| text.contains(name));
    if names_part {
        PART_WITHHELD.to_owned()
    } else {
        text
    }
}

/// `error` als Text, wenn kein Speicher zur Hand ist: jeder Pfad in einen Teil
/// führt durch das Verzeichnis der Teile und wird ersetzt.
pub(crate) fn withhold_parts(error: impl Display) -> String {
    let text = error.to_string();
    let parts = project_parts_dir(Path::new(""));
    if parts.to_str().is_some_and(|name| text.contains(name)) {
        PART_WITHHELD.to_owned()
    } else {
        text
    }
}

/// Bestimmt, zu welchem Gedächtnis `jobs` gehört, und löst den Teil eines
/// isolierten Projekts frisch auf. Schreibt nichts.
///
/// Für jeden Speicher außerhalb eines Teils ist die Antwort
/// [`LedgerMemory::Profile`], ohne Registry oder Konfiguration zu lesen.
///
/// # Errors
/// [`PART_UNAVAILABLE`]: der Speicher liegt in einem Teil, der nicht zum aktiven
/// Profil gehört, zurzeit nicht benutzbar ist oder nicht zu `cwd` passt.
pub(crate) fn ledger_memory(
    home: &Path,
    cwd: &Path,
    jobs: &JobStore,
) -> Result<LedgerMemory, String> {
    if !is_part_ledger(jobs) {
        return Ok(LedgerMemory::Profile);
    }
    part_ledger_memory(home, cwd, jobs)
        .map(LedgerMemory::Part)
        .ok_or_else(|| {
            tracing::warn!("runtime_jobs.project_part_unavailable");
            PART_UNAVAILABLE.to_owned()
        })
}

/// Löst das Gedächtnis des Jobs `stored` auf. Den Besitzer eines Teils bestimmt
/// [`ledger_memory`], weil ein lokaler Assistent ohne gespeicherte Regeln nicht
/// in der Registry steht.
///
/// # Errors
/// Wie [`JobMemory::open`].
pub(crate) fn open_job_memory(
    home: &Path,
    cwd: &Path,
    jobs: &JobStore,
    stored: &StoredJob,
) -> Result<JobMemory, JobMemoryError> {
    let owner = match ledger_memory(home, cwd, jobs) {
        Ok(LedgerMemory::Part(part)) => Some(part.principal),
        Ok(LedgerMemory::Profile) | Err(_) => None,
    };
    JobMemory::open_for(jobs, home, cwd, stored, owner.as_ref())
}

fn part_ledger_memory(home: &Path, cwd: &Path, jobs: &JobStore) -> Option<PartMemory> {
    let place = ProfilePlace::active(home)?;
    let parts = project_parts_dir(&place.dir);
    let real_parts = std::fs::canonicalize(&parts).ok();
    let part: PartId = ledger_roots(jobs)
        .iter()
        .find(|root| {
            root.parent()
                .is_some_and(|dir| dir == parts || Some(dir) == real_parts.as_deref())
        })?
        .file_name()?
        .to_str()?
        .parse()
        .ok()?;
    let RegistryState::Present(registry) = ProjectRegistry::load(&place.home).ok()? else {
        return None;
    };
    let (_, principal) = part_owner(&place, &registry, &part)?;
    let memory = resolve_part(&place, &part, principal, cwd)?;
    ledger_matches(&memory.context, jobs).then_some(memory)
}

/// Das aktive Profil eines Homes.
pub(crate) struct ProfilePlace {
    /// Absoluter Root-Space.
    pub(crate) home: PathBuf,
    /// Name des Profils.
    pub(crate) name: String,
    /// Sein Verzeichnis.
    pub(crate) dir: PathBuf,
}

impl ProfilePlace {
    /// `None`, wenn Home oder Profil keinen benutzbaren Pfad haben.
    pub(crate) fn active(home: &Path) -> Option<Self> {
        let home = std::path::absolute(home).ok()?;
        let name = active_profile_name(&home);
        let dir = profile_dir(&home, &name).ok()?;
        Some(Self { home, name, dir })
    }
}

/// Das isolierte Projekt und die Identität, zu denen `part` gehört.
///
/// `part.v1` nennt die Identität nicht; sie ist gefunden, wenn sie mit dem
/// Projekt wieder genau diesen Teil ergibt. Erst wenn weder eine hinterlegte
/// Regel noch das Profil selbst passt, werden die UIA-Definitionen des Projekts
/// geladen.
pub(crate) fn part_owner<'r>(
    place: &ProfilePlace,
    registry: &'r ProjectRegistry,
    part: &PartId,
) -> Option<(&'r ProjectRecord, UiaPrincipal)> {
    let profile = place.name.as_str();
    let isolated = |record: &&'r ProjectRecord| record.is_isolated() && record.pending.is_none();
    let root = UiaPrincipal::profile_root(profile).ok();
    for record in registry.records().iter().filter(isolated) {
        let owner = record
            .policies
            .iter()
            .map(|policy| &policy.principal)
            .filter(|principal| principal.profile() == Some(profile))
            .chain(root.as_ref())
            .find(|principal| record.part_id(principal) == *part);
        if let Some(principal) = owner {
            return Some((record, principal.clone()));
        }
    }
    // `part.v1` nennt das Projekt; nur dessen Konfiguration wird geladen.
    let stored = harw_memory::ProjectPartStore::new(project_parts_dir(&place.dir))
        .load(&harw_memory::PartId::parse(part.as_str()).ok()?)
        .ok()??;
    let record = registry
        .records()
        .iter()
        .filter(isolated)
        .find(|record| record.id.as_str() == stored.project().as_str())?;
    local_definitions(place, &record.canonical_root)
        .into_iter()
        .find(|principal| record.part_id(principal) == *part)
        .map(|principal| (record, principal))
}

// Jede UIA, unter der ein lokaler Chat in `folder` gelaufen sein kann (siehe
// `runtime_entry::memory_principal`); leer, wenn die Konfiguration nicht lädt.
fn local_definitions(place: &ProfilePlace, folder: &Path) -> Vec<UiaPrincipal> {
    let spec = crate::runtime_entry::runtime_spec(
        EntryKind::Tui,
        &place.home,
        folder,
        crate::runtime_entry::local_principal(IngressSurface::Tui),
    );
    let Ok((_, agents, _)) = harw_runtime::load_config_with_agents(&spec) else {
        return Vec::new();
    };
    let mut ids: BTreeSet<String> = agents
        .executable_agents
        .values()
        .map(|ir| ir.id().to_string())
        .collect();
    if let Ok(builtin) = builtin_agent_definitions(&agents.executable_agents) {
        ids.extend(builtin.values().map(|ir| ir.id().to_string()));
    }
    if let Some(embedded) = spec.embedded.as_deref() {
        let ir = harw_agent_dsl::executable::ExecutableAgentIr::from(embedded.root_ir());
        ids.insert(ir.id().to_string());
    }
    ids.into_iter()
        .filter_map(|id| UiaPrincipal::local_definition(place.name.as_str(), id).ok())
        .collect()
}

/// Löst `cwd` für `principal` auf; `None`, wenn das Ergebnis nicht genau der
/// benutzbare Teil `part` ist. Schreibt nichts.
pub(crate) fn resolve_part(
    place: &ProfilePlace,
    part: &PartId,
    principal: UiaPrincipal,
    cwd: &Path,
) -> Option<PartMemory> {
    let request = MemoryRequest {
        home: place.home.clone(),
        principal: principal.clone(),
        part_base: place.dir.clone(),
        cwd: cwd.to_path_buf(),
        project: discover_project(cwd, &[]).ok()?,
        session: SessionBinding::New,
    };
    let context = resolve_home_context(&request, &place.name).ok()?;
    let found = context.memory.state() == ProjectMemoryState::Isolated
        && context.memory.part() == Some(part);
    found.then(|| PartMemory {
        context: Arc::new(context),
        principal,
    })
}

/// Ob ein Job dieses Teils eine Runtime montieren kann: seine Identität gehört
/// zu einem Profil. [`part_owner`] liefert nur Identitäten des aktiven.
///
/// Muss dieselbe Regel haben wie [`with_part_principal`].
pub(crate) fn part_can_assemble(memory: &PartMemory) -> bool {
    memory.principal.profile().is_some()
}

// Gibt der Montage die Identität des Teils. Ohne sie löste sie den Job im Namen
// des Profils auf, fände für eine Assistentin einen anderen Teil und nähme still
// dessen Speicher.
fn with_part_principal(
    builder: RuntimeAssemblyBuilder,
    memory: &PartMemory,
) -> Result<RuntimeAssemblyBuilder, String> {
    if part_can_assemble(memory) {
        Ok(builder.memory_principal(memory.principal.clone()))
    } else {
        Err(PART_UNAVAILABLE.to_owned())
    }
}

/// Eingaben der Runtime-Montage eines Jobs (docs/design/runtime-contracts.md §extension).
///
/// # Description
/// Bündelt alles, was [`job_assembly`] braucht, damit die Montage genau eine
/// Aufrufstelle mit benannten Feldern hat (statt einer langen Parameterliste).
pub(crate) struct JobAssemblyInputs<'a> {
    /// Job-Art; bestimmt den Einstieg ([`JobEntry::entry_kind`]).
    pub(crate) entry: JobEntry,
    /// Harness-Home (`--home` bzw. `HARW_HOME`).
    pub(crate) home: &'a Path,
    /// Arbeitsverzeichnis des Jobs (Projekterkennung der Montage).
    pub(crate) cwd: &'a Path,
    /// Principal aus [`job_principal`].
    pub(crate) principal: Principal,
    /// Wurzel-Session-id; der Worker übergibt `durable-job-<work id>`.
    pub(crate) session_id: SessionId,
    /// Durabler Verlaufsspeicher des Jobs.
    pub(crate) state_store: Arc<dyn StateStore>,
    /// Job-Speicher des Workers.
    pub(crate) job_store: Arc<JobStore>,
    /// Provider des Jobs (ggf. budgetiert); wird unverändert übernommen.
    pub(crate) model: Arc<dyn ModelProvider>,
    /// Verengung von Profil, Identität, Rechten und Workspace-Root (R0-F); `Some` nur für
    /// Plan-Knoten.
    pub(crate) narrowing: Option<RuntimeNarrowing>,
}

/// Montiert die Runtime eines Jobs ohne zusätzliche Beitragende; siehe
/// [`job_assembly_with`].
///
/// # Errors
/// Wie [`job_assembly_with`].
pub(crate) fn job_assembly(inputs: JobAssemblyInputs<'_>) -> Result<RuntimeAssembly, String> {
    job_assembly_with(inputs, Vec::new())
}

/// Montiert die Runtime eines Jobs direkt über [`RuntimeAssembly::builder`].
///
/// # Description
/// Spec: [`crate::runtime_entry::runtime_spec`] mit dem Einstieg der Job-Art.
/// Speicher: `state_store`, `job_store: Some(..)`, keine durablen Freigaben.
/// Modell: der vom Worker bereits gebaute Provider ([`ModelSource::Override`]).
/// Wurzel-Session-id: fest `inputs.session_id` — der Worker muss dieselbe id an
/// `RuntimeAssembly::new_root_session` geben. Verengung: nur wenn
/// `inputs.narrowing` gesetzt ist (Bau-Semantik fail-closed in `harw-runtime`).
/// Keine `session_events`: beide Job-Profile haben `SpawnerPolicy::None`
/// (`harw-runtime/src/spec.rs`), der Bau verlangt Events nur für
/// `SpawnerPolicy::BuiltinRoles`. `contributors` kommen in ihrer Reihenfolge
/// dazu; sie bringen Werkzeuge, nie Rechte.
///
/// Der Job-Speicher muss zum Projekt von `inputs.cwd` gehören
/// ([`ledger_memory`]); die Montage tauschte ihn sonst still gegen den des
/// isolierten Projekts. Für einen Teil wird nach dem Bau geprüft, dass die
/// Wurzelsitzung in genau diesem Teil liegt.
///
/// # Arguments
/// - `inputs` ([`JobAssemblyInputs`]): alle Montage-Eingaben; wird verbraucht.
/// - `contributors`: zusätzliche Beitragende genau dieser Montage.
///
/// # Returns
/// Die montierte [`RuntimeAssembly`].
///
/// # Errors
/// Die `Display`-Form jedes `RuntimeError` des Baus (Konfiguration, Vertrauen,
/// Projekterkennung, Sandbox, Registry/Verengung, Provider, Spawner), oder ein
/// fester Text, wenn Job-Speicher und Projekt nicht zusammengehören. Kein Text
/// nennt einen Teil.
///
/// # Concurrency
/// Synchron; liest Konfiguration und Projekt vom Dateisystem.
pub(crate) fn job_assembly_with(
    inputs: JobAssemblyInputs<'_>,
    contributors: Vec<Arc<dyn AssemblyContributor>>,
) -> Result<RuntimeAssembly, String> {
    let JobAssemblyInputs {
        entry,
        home,
        cwd,
        principal,
        session_id,
        state_store,
        job_store,
        model,
        narrowing,
    } = inputs;
    let memory = ledger_memory(home, cwd, &job_store)?;
    // Ist das Projekt nicht bestimmbar, meldet das die Montage selbst.
    if matches!(memory, LedgerMemory::Profile)
        && crate::runtime_entry::profile_memory_context(home, cwd)
            .is_ok_and(|context| context.memory.state() == ProjectMemoryState::Isolated)
    {
        return Err(PROFILE_LEDGER_REFUSED.to_owned());
    }
    let spec = crate::runtime_entry::runtime_spec(entry.entry_kind(), home, cwd, principal);
    let stores = RuntimeStores {
        state_store,
        job_store: Some(Arc::clone(&job_store)),
        approval_store: None,
    };
    let mut builder = RuntimeAssembly::builder(spec)
        .model(ModelSource::Override(model))
        .stores(stores)
        .root_session_id(session_id.clone());
    if let Some(narrowing) = narrowing {
        builder = builder.narrowing(narrowing);
    }
    for contributor in contributors {
        builder = builder.contributor(contributor);
    }
    if let LedgerMemory::Part(part) = &memory {
        builder = with_part_principal(builder, part)?;
    }
    let assembly = builder
        .build()
        .map_err(|error| withhold_part(&job_store, error))?;
    if let LedgerMemory::Part(part) = &memory {
        ensure_bound_to(part, home, &session_id)?;
    }
    Ok(assembly)
}

// Das Transkript der Sitzung liegt in genau diesem Teil. Die Montage nimmt den
// Ort der Sitzungen aus ihrer eigenen Konfiguration; weicht er vom Ort des
// Profils ab, fände der Transkript-Speicher des Jobs die Bindung nicht.
fn ensure_bound_to(part: &PartMemory, home: &Path, session: &SessionId) -> Result<(), String> {
    let sessions_root = crate::runtime_entry::profile_sessions_root(home)?;
    let bound = session_part(&sessions_root, session).ok().flatten();
    let expected = part.context.memory.part().map(PartId::as_str);
    if expected.is_some() && bound.as_ref().map(|bound| bound.as_str()) == expected {
        Ok(())
    } else {
        tracing::warn!("runtime_jobs.session_outside_project_part");
        Err(PART_UNAVAILABLE.to_owned())
    }
}

/// Sammelt die ids aller konfigurierten MCP-Principals.
///
/// # Description
/// Quelle: `config.harness.mcp_listener.principals[].id`
/// (`harw-config/src/harness_config.rs`, `McpListenerSection::principals`,
/// `McpPrincipalToml::id`). Unabhängig von `mcp_listener.enabled`: auch ein
/// abgeschalteter Listener definiert, welche Einreicher bekannt sind.
///
/// # Returns
/// Menge der ids, dedupliziert und sortiert.
#[must_use]
pub(crate) fn configured_principal_ids(config: &ResolvedConfig) -> BTreeSet<String> {
    config
        .harness
        .mcp_listener
        .principals
        .iter()
        .map(|principal| principal.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::runtime_entry::memory_fixture::{World, part_name, tree};
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_authority::Permission;
    use harw_config::{HarnessConfig, McpListenerSection, McpPrincipalToml, SecretRef};

    fn listener_principal(id: &str) -> McpPrincipalToml {
        McpPrincipalToml {
            id: id.to_owned(),
            credential_ref: SecretRef::Env("HARW_TEST_MCP_TOKEN".to_owned()),
            tenant: "tenant-a".to_owned(),
            workspace: "workspace-a".to_owned(),
            job_capabilities: Vec::new(),
        }
    }

    fn config_with_principals(ids: &[&str]) -> ResolvedConfig {
        ResolvedConfig {
            harness: HarnessConfig {
                mcp_listener: McpListenerSection {
                    principals: ids.iter().copied().map(listener_principal).collect(),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn test_job_entry_kind_maps_prompt_and_plan_node() {
        assert_eq!(JobEntry::Prompt.entry_kind(), EntryKind::JobPrompt);
        for may_write in [false, true] {
            let entry = JobEntry::PlanNode {
                kind: PlanNodeKind::Coding,
                may_write,
            };
            assert_eq!(entry.entry_kind(), EntryKind::JobPlanNode);
        }
    }

    #[test]
    fn test_job_principal_uses_observer_tier() {
        let principal = job_principal("client-7");
        assert_eq!(principal.kind(), PrincipalKind::Channel);
        assert_eq!(principal.id(), "client-7");
        assert_eq!(principal.surface(), IngressSurface::JobWorker);
        assert_eq!(principal.tier(), PermissionTier::Observer);
        assert_eq!(principal.approval_actor(), None);
    }

    #[test]
    fn test_job_sandbox_prompt_has_no_permissions() -> TestResult {
        // tempfile ist dev-dependency von harw-cli; root_sandbox kanonisiert den Pfad.
        let dir = tempfile::tempdir().map_err(ctx("test: tempdir"))?;
        let sandbox =
            job_sandbox(JobEntry::Prompt, dir.path()).map_err(ctx("test: sandbox binds"))?;
        assert_eq!(sandbox.permissions().iter().count(), 0);
        assert!(sandbox.network_scope().is_empty());
        Ok(())
    }

    #[test]
    fn test_job_sandbox_research_node_never_writes_or_executes() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("test: tempdir"))?;
        for may_write in [false, true] {
            let entry = JobEntry::PlanNode {
                kind: PlanNodeKind::Research,
                may_write,
            };
            let sandbox = job_sandbox(entry, dir.path()).map_err(ctx("test: sandbox binds"))?;
            let permissions = sandbox.permissions();
            assert!(permissions.contains(Permission::ReadWorkspace));
            assert!(!permissions.contains(Permission::WriteWorkspace));
            assert!(!permissions.contains(Permission::ExecuteProcess));
            assert!(!permissions.contains(Permission::NetworkAccess));
            assert!(sandbox.network_scope().is_empty());
        }
        Ok(())
    }

    #[test]
    fn test_configured_principal_ids_collects_listener_ids() {
        let config = config_with_principals(&["beta", "alpha", "beta"]);
        let ids = configured_principal_ids(&config);
        let expected: BTreeSet<String> = ["alpha", "beta"].into_iter().map(str::to_owned).collect();
        assert_eq!(ids, expected);
        assert!(configured_principal_ids(&ResolvedConfig::default()).is_empty());
    }

    #[test]
    fn test_job_assembly_prompt_uses_given_session_id_and_no_tools() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("test: home tempdir"))?;
        let cwd = tempfile::tempdir().map_err(ctx("test: cwd tempdir"))?;
        let jobs = tempfile::tempdir().map_err(ctx("test: job store tempdir"))?;
        harw_home::ensure_home(home.path()).map_err(ctx("test: scaffold home"))?;
        let session_id = SessionId::from_str("durable-job-assembly-test");

        let assembly = job_assembly(JobAssemblyInputs {
            entry: JobEntry::Prompt,
            home: home.path(),
            cwd: cwd.path(),
            principal: job_principal("client-7"),
            session_id: session_id.clone(),
            state_store: Arc::new(harw_core::InMemoryStateStore::new()),
            job_store: Arc::new(JobStore::new(jobs.path())),
            model: Arc::new(harw_core::EchoModelProvider::new("x")),
            narrowing: None,
        })
        .map_err(ctx("test: prompt job assembly builds"))?;

        assert_eq!(assembly.root_session_id(), &session_id);
        assert_eq!(assembly.spec().entry, EntryKind::JobPrompt);
        assert!(
            assembly.rights_snapshot().tools.is_empty(),
            "JobPrompt darf keine Werkzeuge tragen: {:?}",
            assembly.rights_snapshot().tools
        );
        assert_eq!(assembly.sandbox().permissions().iter().count(), 0);
        assert!(assembly.job_store().is_some());
        assert_eq!(assembly.spawn_context().approval_actor, None);
        // R7: a `JobPrompt` assembly has no operations surface, so the
        // principal's `PermissionTier` (now `Observer`, see `job_principal`)
        // has nothing to gate here.
        assert_eq!(assembly.operations().iter().count(), 0);
        Ok(())
    }

    /// Der Teil, den das Profil selbst in `folder` hat, und sein Job-Speicher.
    fn profile_part(
        world: &World,
        folder: &Path,
    ) -> TestResult<(ResolvedHomeContext, Arc<JobStore>)> {
        let context = crate::runtime_entry::profile_memory_context(&world.home, folder)
            .map_err(ctx("resolve project"))?;
        harw_runtime::prepare_project_home(&context).map_err(ctx("prepare part"))?;
        let jobs = ledger_of(&context)?;
        Ok((context, jobs))
    }

    fn ledger_of(context: &ResolvedHomeContext) -> TestResult<Arc<JobStore>> {
        let layout = context
            .memory
            .part_layout()
            .ok_or(TestError::Missing("isolated part"))?;
        Ok(Arc::new(JobStore::new(&layout.root)))
    }

    fn part_of(world: &World, cwd: &Path, jobs: &JobStore) -> TestResult<PartMemory> {
        match ledger_memory(&world.home, cwd, jobs).map_err(TestError::Unexpected)? {
            LedgerMemory::Part(memory) => Ok(memory),
            LedgerMemory::Profile => Err(TestError::Missing("part of the ledger")),
        }
    }

    fn refusal<T>(result: Result<T, String>) -> TestResult<String> {
        result.err().ok_or(TestError::Missing("refusal"))
    }

    fn prompt_inputs<'a>(
        world: &'a World,
        cwd: &'a Path,
        jobs: &Arc<JobStore>,
        session: &str,
    ) -> JobAssemblyInputs<'a> {
        JobAssemblyInputs {
            entry: JobEntry::Prompt,
            home: &world.home,
            cwd,
            principal: job_principal("client-7"),
            session_id: SessionId::from_str(session),
            state_store: Arc::new(harw_core::InMemoryStateStore::new()),
            job_store: Arc::clone(jobs),
            model: Arc::new(harw_core::EchoModelProvider::new("x")),
            narrowing: None,
        }
    }

    #[test]
    fn a_ledger_outside_every_part_belongs_to_the_profile() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let elsewhere = tempfile::tempdir().map_err(ctx("ledger tempdir"))?;
        // Auch eine unlesbare Registry ändert daran nichts.
        world.damage_registry()?;
        for root in [world.profile_dir(), elsewhere.path().to_path_buf()] {
            let jobs = JobStore::new(&root);
            assert!(!is_part_ledger(&jobs));
            assert!(matches!(
                ledger_memory(&world.home, &garden, &jobs),
                Ok(LedgerMemory::Profile)
            ));
        }
        Ok(())
    }

    #[test]
    fn a_ledger_in_a_part_names_its_project_and_owner() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;

        let (context, jobs) = profile_part(&world, &garden)?;
        let memory = part_of(&world, &garden, &jobs)?;
        let profile = UiaPrincipal::profile_root("default").map_err(ctx("principal"))?;
        assert_eq!(memory.principal, profile);
        assert_eq!(memory.context.memory.part(), context.memory.part());
        assert!(part_can_assemble(&memory));

        let chat = world.memory(&garden)?;
        let jobs = ledger_of(chat.context())?;
        let memory = part_of(&world, &garden, &jobs)?;
        assert!(matches!(
            memory.principal,
            UiaPrincipal::LocalDefinition { .. }
        ));
        assert_eq!(memory.context.memory.part(), chat.context().memory.part());
        assert!(part_can_assemble(&memory));
        Ok(())
    }

    #[test]
    fn a_ledger_of_a_part_is_refused_without_naming_it() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let shop = world.folder("shop")?;
        let (context, jobs) = profile_part(&world, &garden)?;
        let part = context
            .memory
            .part()
            .ok_or(TestError::Missing("isolated part"))?
            .as_str()
            .to_owned();
        let other_profile = world.home.join("profiles/other/project-parts").join(&part);

        let foreign = refusal(ledger_memory(&world.home, &shop, &jobs))?;
        let elsewhere = refusal(ledger_memory(
            &world.home,
            &garden,
            &JobStore::new(&other_profile),
        ))?;
        world.damage_registry()?;
        let damaged = refusal(ledger_memory(&world.home, &garden, &jobs))?;

        for text in [foreign, elsewhere, damaged] {
            assert_eq!(text, PART_UNAVAILABLE);
        }
        let withheld = withhold_part(&jobs, jobs.root().display());
        assert!(!withheld.contains(&part), "{withheld}");
        // Auch ein Text, der mitten in der Kennung endet, nennt sie nicht.
        let path = jobs.root().display().to_string();
        let (parts, _) = path
            .split_once(&part)
            .ok_or(TestError::Missing("part in the path"))?;
        let start: String = part.chars().take(12).collect();
        let withheld = withhold_part(&jobs, format!("{parts}{start}"));
        assert!(!withheld.contains(&start), "{withheld}");
        assert!(!withhold_parts(&path).contains(&part));
        assert_eq!(withhold_parts("budget: exhausted"), "budget: exhausted");
        Ok(())
    }

    /// Die Montage tauschte den Speicher sonst still gegen den des Teils.
    #[test]
    fn a_profile_ledger_never_assembles_in_an_isolated_project() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let parts = world.profile_dir().join("project-parts");
        let before = tree(&parts)?;
        let jobs = Arc::new(JobStore::new(&world.profile_dir()));

        let error = refusal(job_assembly(prompt_inputs(
            &world,
            &garden,
            &jobs,
            "profile-job",
        )))?;

        assert_eq!(error, PROFILE_LEDGER_REFUSED);
        assert_eq!(tree(&parts)?, before);
        Ok(())
    }

    #[test]
    fn a_job_of_the_profile_part_keeps_its_ledger_and_binds_its_session() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let (context, jobs) = profile_part(&world, &garden)?;

        let assembly = job_assembly(prompt_inputs(&world, &garden, &jobs, "part-job"))
            .map_err(TestError::Unexpected)?;

        let used = assembly
            .job_store()
            .ok_or(TestError::Missing("job store"))?;
        assert_eq!(used.root(), jobs.root());
        let bound = session_part(&world.sessions()?, &SessionId::from_str("part-job"))
            .map_err(ctx("session route"))?
            .ok_or(TestError::Missing("bound session"))?;
        assert_eq!(
            Some(bound.as_str()),
            context.memory.part().map(PartId::as_str)
        );
        Ok(())
    }

    #[test]
    fn a_job_of_an_assistants_part_runs_in_exactly_that_part() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let (profile, _) = profile_part(&world, &garden)?;
        let chat = world.memory(&garden)?;
        let jobs = ledger_of(chat.context())?;

        let assembly = job_assembly(prompt_inputs(&world, &garden, &jobs, "chat-job"))
            .map_err(TestError::Unexpected)?;

        let used = assembly
            .job_store()
            .ok_or(TestError::Missing("job store"))?;
        assert_eq!(used.root(), jobs.root());
        let bound = session_part(&world.sessions()?, &SessionId::from_str("chat-job"))
            .map_err(ctx("session route"))?
            .ok_or(TestError::Missing("bound session"))?;
        assert_eq!(bound.as_str(), part_name(&chat)?);
        assert_ne!(
            Some(bound.as_str()),
            profile.memory.part().map(PartId::as_str)
        );
        Ok(())
    }
}
