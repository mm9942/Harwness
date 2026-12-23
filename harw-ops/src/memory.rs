//! `/memory` — Long-Term-Memory-Operation.
//!
//! # Verantwortungsbereich
//! Exponiert zwei Gedächtnisschichten als `/memory`-Command (channel_parity):
//! die bestehende Signal-basierte HOT/WARM/COLD-Schicht (v2,
//! `harw-memory/src/store.rs`, Subcommands `list`/`stats`/`maintain`) und
//! den adressierbaren Fakt-Speicher (v3, `harw_memory::facts::FactStore`,
//! Subcommands `record`/`recall`/`forget`) nach
//! `docs/design/memory-v3-ltm.md` §6. Die Operation wird derzeit nicht als
//! Model-Tool exponiert, weil ihr invocation-neutraler Callback auch
//! mutierende Subcommands ausführt.
//!
//! # Subcommands
//! - `list` (Default) — gibt den HOT-Tier komplett zurück (≤100 Zeilen).
//! - `stats` — Zähler-Statistik über HOT/WARM/COLD und offene Signale (v2).
//! - `recall <stichwort…>` — durchsucht **beide** Fakt-Wurzeln (Projekt vor
//!   Global, Design §4) und zeigt je Treffer die Herkunft.
//! - `record <text…> [--project|--global]` (Default `--project`, Contract
//!   §4/Design §5.1) — schreibt `<text>` als [`harw_memory::Fact`] in den
//!   gewählten Scope; der Fakt-Name wird aus `<text>` per
//!   [`harw_memory::slugify`] abgeleitet, mit Kollisionsschutz (siehe
//!   [`unique_slug`]).
//! - `forget <name>` (Design §6) — löscht den Fakt `<name>` aus Projekt
//!   **und** Global, wo immer er existiert (bestes Bemühen je Wurzel).
//! - `promote <fact-id> [--project|--global] [--slug <slug>]` (Runde 4 D4,
//!   Brücke Fakt → Thema) — liest den Fakt (ohne Scope-Flag: Projekt vor
//!   Global) und schreibt ihn über
//!   [`harw_knowledge::memory::topic::propose_topic`] als
//!   `knowledge/topics/<slug>.md` mit Palace-Status `provisional` und
//!   Herkunft (`extra.origin = {kind: "fact", id, detail: <scope>, at}`).
//!   Ein bestehendes Thema wird nie überschrieben (Konflikt →
//!   [`OpError::InvalidArguments`] mit Hinweis auf `--slug`). Zu
//!   `established` wird das Thema erst über `/palace promote` (Review-Gate).
//!   Danach geht `AgentEventKind::Knowledge { area: "palace", id:
//!   "topic/<slug>" }` über den Hub. Sichtbarkeit des Themas = Sicht des
//!   Aufrufers (Operator → `OperatorOnly`).
//! - `topics` — listet die `provisional` Themen aus `knowledge/topics/`, die
//!   der Aufrufer sehen darf (Kandidaten für `/palace promote`, Angebot im
//!   Wissensbrowser der TUI); `data = {"topics":[{"slug","title","status",
//!   "origin"}]}`, `origin` ist die Herkunft (`extra.origin`) oder `null`.
//! - `maintain` — führt den idempotenten v2-Konsolidierungslauf aus.
//! - `consolidate [--project|--global]` (Default `--project`, Design
//!   §5.3/§6) — stößt Phase 2 (Konsolidierung) sofort an, siehe
//!   [`consolidate_dispatch`]. Führt nur den **deterministischen** Teil aus
//!   (Lock, `plan_consolidation`/`apply_plan`, Baseline-Digest aktualisieren)
//!   — der `memory-steward`-Agentenlauf selbst (Widersprüche auflösen,
//!   Confidence-Verfall/Löschung) kann von dieser Operation nicht gestartet
//!   werden, siehe dort.
//!
//! # Wartung als Job
//! `consolidate`, `forget` und `promote --to-global` blockieren nicht: sie
//! lösen die Fakt-Wurzeln auf, reihen einen Job der Art
//! `memory_maintenance` (siehe [`crate::memory_job`]) im Job-Store ein und
//! geben die Job-Id sofort zurück (`data.job_id`). Fortschritt, Ergebnis und
//! Abbruch laufen über die vorhandenen Job-Werkzeuge. Die Frist kommt aus
//! `[memory]` (Vorgabe 30 s); Ablauf bricht ohne Teilzustand ab und endet als
//! `failed` mit Grund `timed_out: …`. Ohne Job-Store im Kontext antworten sie
//! mit [`OpError::NotAvailable`] — es gibt keinen blockierenden Rückfall.
//!
//! # Scopes und Wurzeln (Contract §2, Design §2)
//! - `Project`: `<projekt-root>/.harw/memories/` — bleibt im Repo,
//!   versionierbar, gewährt keine Rechte (siehe [`project_memories_root`]).
//!   Bei einem isolierten Projekt stattdessen `memories/` in dessen Anteil.
//! - `Global`: `<root-space>/profiles/<profil>/memories/` des an die Sitzung
//!   gebundenen Root-Space (`harw_home::ResolvedHomeContext`, siehe
//!   [`global_memories_root`]) — nie `HARW_HOME` oder `~/.harw` des
//!   Prozesses. Ohne Bindung schlagen `record --global` und
//!   `consolidate --global` geschlossen fehl; `recall`/`forget`/`promote`
//!   überspringen die globale Wurzel dann und bleiben auf das Projekt
//!   beschränkt.
//!
//! # Isoliertes Projekt
//! Alle Subcommands schreiben nur in den eigenen Anteil; `--global` und
//! `--to-global` werden abgelehnt. `recall` und `topics` zeigen aus dem
//! gemeinsamen Gedächtnis nur, was die Leserechte des Projekts erlauben, und
//! filtern nach Herkunft, bevor gekürzt und gezählt wird. Ist das
//! Projektgedächtnis gesperrt oder nicht verfügbar, schlägt jedes Subcommand
//! fehl (siehe [`crate::project_memory`]).
//!
//! # Freigegebene Anteile anderer Projekte
//! `recall` liest sie nur, wenn die Laufzeit einen [`ReleasedDelivery`] in den
//! Kontext legt: vor dem ersten Treffer hält er fest, ab wann das Gespräch
//! fremdes Wissen enthält, und die Unterhaltung wird in der Quelle als Leserin
//! verzeichnet. Ohne ihn bleibt es bei einem Hinweis.
//!
//! # Nebenläufigkeit
//! Die Op selbst ist zustandslos; das v2-Backend
//! (`Arc<dyn harw_memory::Memory>`) wird aus [`OpContext::service`] aufgelöst,
//! der v3-[`FactStore`] wird pro Aufruf frisch geöffnet (er hält keinen
//! Zustand über die Dateien hinaus).
//!
//! # Fehler
//! - [`OpError::NotAvailable`] — kein v2-Memory-Backend im Kontext
//!   registriert (nur für `list`/`stats`/`maintain`), oder kein Root-Space
//!   an die Sitzung gebunden (nur für `record --global`/`consolidate
//!   --global`), oder das Projektgedächtnis ist nicht verfügbar, inzwischen
//!   geändert oder darf aus dieser Unterhaltung nicht lernen.
//! - [`OpError::InvalidArguments`] — Argumentgrammatik verletzt, `forget`
//!   fand keinen passenden Fakt, oder eine Wirkung außerhalb eines isolierten
//!   Projekts war verlangt.
//! - [`OpError::Execution`] — Backend-/Dateisystemfehler (I/O, Serde,
//!   Tier-Overflow, Lock, Projekt-Erkennung).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harw_knowledge::artifact::ArtifactKind;
use harw_knowledge::memory::topic;
use harw_knowledge::{KnowledgeStore, OriginFilter};
use harw_macros::operation;
use harw_memory::consolidation::Deadline;
use harw_memory::{
    Fact, FactScope, FactStore, FactType, FileMemoryStore, Memory, MemoryError, MemoryResult,
    Origin, PartId, PartState, ProjectId, ProjectPartStore, slugify,
};
use harw_operations::{OpContext, OpError, OpOutput};
use harw_registry_defaults::memory_tools::ReleasedDelivery;

use crate::knowledge_args::{FlagSpec, KnowledgeArgs};
use crate::knowledge_common::{
    AREA_PALACE, KnowledgeCaller, knowledge_store, map_knowledge_error, publish_knowledge,
};
use crate::memory_job::{
    MaintenanceScope, MemoryMaintenanceOp, MemoryMaintenanceSpec, enqueue_memory_maintenance,
};
use crate::project_memory::{self, MemoryScope, knowledge_origin_of, refuse_isolated};

/// Obergrenze der Treffer je Wurzel bei `recall` (wie zuvor bei der
/// WARM-Suche des v2-Backends).
const RECALL_LIMIT: usize = 8;

/// Obergrenze aller Treffer von außerhalb des Projekts, die `recall` zusammen
/// zeigt: freigegebene Anteile und bei einem isolierten Projekt auch das
/// gemeinsame Gedächtnis und andere Projekte.
const FOREIGN_RECALL_LIMIT: usize = 8;

/// Obergrenze der `description`-Länge (Unicode-Zeichen) bei `record`, bevor
/// sie mit `…` gekürzt wird.
const DESCRIPTION_MAX_CHARS: usize = 80;

/// Argument-Container für `/memory`.
///
/// # Beschreibung
/// Positional: `sub` ist das Subcommand, `tail` sind die restlichen Tokens.
/// Die Command-Fläche parst über [`FromRawArgs`]; jedes Subcommand parst
/// seinen `tail` selbst (siehe Moduldoku).
#[derive(Default, serde::Deserialize)]
pub struct MemoryArgs {
    /// Subcommand: `list`, `stats`, `recall`, `record`, `forget`,
    /// `maintain`, `consolidate`.
    #[serde(default)]
    pub sub: Option<String>,
    /// Weitere Tokens nach dem Subcommand (Keywords, Text, Flags, …).
    #[serde(default)]
    pub tail: Vec<String>,
}

impl harw_operations::FromRawArgs for MemoryArgs {
    fn from_raw_args(tokens: &[String]) -> Result<Self, harw_operations::OpError> {
        Ok(Self {
            sub: tokens.first().cloned(),
            tail: tokens.iter().skip(1).cloned().collect(),
        })
    }
}

/// Führt den `/memory`-Subcommand aus.
///
/// # Argumente
/// - `ctx` — Ausführungskontext; `list`/`stats`/`maintain` benötigen
///   `Arc<dyn Memory>` als Service. Die Fakt-Subcommands (`recall`/`record`/
///   `forget`/`promote`/`consolidate`) nehmen beide Wurzeln aus dem
///   gebundenen Root-Space (`Arc<harw_home::ResolvedHomeContext>`); ohne
///   Bindung erkennen sie die Projekt-Wurzel über die Sandbox.
/// - `args` — bereits geparst (Subcommand + Tail-Tokens).
///
/// # Rückgabe
/// `Ok(OpOutput::from(text))` mit menschlich lesbarem Bericht (Markdown-Snippets).
///
/// # Fehler
/// Siehe Modul-Doku.
#[operation(
    name = "memory",
    summary = "Long-Term-Memory: list, recall, record, forget (Job), promote <fact-id> | --to-global (Job), consolidate (Job), topics, stats, maintain.",
    domain = "session",
    permission = "operator",
    command(path = "/memory", visibility = "channel_parity")
)]
async fn memory(ctx: &OpContext, args: MemoryArgs) -> Result<OpOutput, OpError> {
    project_memory::resolve(ctx)?;
    dispatch(ctx, &args).map_err(|error| project_memory::redact(ctx, error))
}

/// Verteilt auf die Subcommands.
fn dispatch(ctx: &OpContext, args: &MemoryArgs) -> Result<OpOutput, OpError> {
    let sub = args.sub.as_deref().unwrap_or("list");
    match sub {
        "list" => render_hot(&*memory_store(ctx)?),
        "stats" => render_stats(&*memory_store(ctx)?),
        "recall" => render_fact_recall(ctx, &args.tail),
        "record" => record_dispatch(ctx, &args.tail),
        "forget" => forget_fact(ctx, &args.tail),
        "promote" => promote_dispatch(ctx, &args.tail),
        "topics" => topics_dispatch(ctx),
        "maintain" => {
            if let Some(scope) = project_memory::resolve(ctx)? {
                scope.check_current()?;
            }
            run_maintain(&*memory_store(ctx)?)
        }
        "consolidate" => consolidate_dispatch(ctx, &args.tail),
        other => Err(OpError::InvalidArguments(format!(
            "unbekannter /memory-Subcommand: {other} (list, stats, recall, record, forget, promote, topics, maintain, consolidate)"
        ))),
    }
}

/// Löst das v2-`Arc<dyn Memory>`-Backend aus der `ServiceMap` auf; ein
/// isoliertes Projekt bekommt statt dessen immer den Tier seines Anteils.
fn memory_store(ctx: &OpContext) -> Result<Arc<dyn Memory>, OpError> {
    if let Some(scope) = project_memory::resolve(ctx)?
        && let Some(layout) = scope.layout()
    {
        scope.check_current()?;
        scope.prepare_part()?;
        let store = FileMemoryStore::open(&layout.tier).map_err(|error| {
            OpError::Execution(format!("Projektgedächtnis öffnen fehlgeschlagen: {error}"))
        })?;
        let store = match scope.fact_origin() {
            Some(label) => store.with_origin(label),
            None => store,
        };
        return Ok(Arc::new(store));
    }
    ctx.service::<Arc<dyn Memory>>()
        .cloned()
        .ok_or_else(|| OpError::NotAvailable("kein Memory-Backend im Kontext".to_owned()))
}

fn render_hot(store: &dyn Memory) -> Result<OpOutput, OpError> {
    let hot = store
        .hot()
        .map_err(|e| OpError::Execution(format!("memory.hot failed: {e}")))?;
    let text = if hot.is_empty() {
        "HOT-Tier ist leer.".to_owned()
    } else {
        format!("HOT-Tier ({} Zeilen):\n{hot}", hot.lines().count())
    };
    Ok(OpOutput::from(text))
}

fn render_stats(store: &dyn Memory) -> Result<OpOutput, OpError> {
    let s = store
        .stats()
        .map_err(|e| OpError::Execution(format!("memory.stats failed: {e}")))?;
    let text = format!(
        "Memory-Statistik\n\
         · HOT: {} Zeilen\n\
         · WARM: {} Namespaces / {} Zeilen\n\
         · COLD: {} Namespaces\n\
         · Offene Signale: {}",
        s.hot_lines, s.warm_namespaces, s.warm_total_lines, s.cold_namespaces, s.pending_signals,
    );
    Ok(OpOutput::from(text))
}

fn run_maintain(store: &dyn Memory) -> Result<OpOutput, OpError> {
    let report = store
        .maintain()
        .map_err(|e| OpError::Execution(format!("memory.maintain failed: {e}")))?;
    Ok(OpOutput::from(format!(
        "Maintenance abgeschlossen: {} Signale, {} promoted→HOT, {} demoted→COLD, {} neue WARM.",
        report.signals_processed,
        report.promoted_to_hot,
        report.demoted_to_cold,
        report.warm_created,
    )))
}

// ── Fakt-Speicher (v3): Wurzeln, Scope-Flags ────────────────────────────────

/// Löst die Fakt-Wurzel des Projekts auf und stellt sicher, dass sie existiert
/// (Contract §2/§3, Design §2).
///
/// # Beschreibung
/// Mit gebundenem Root-Space ist es die seines Projekt-Homes:
/// `<projekt-root>/.harw/memories`, bei einem isolierten Projekt `memories` in
/// dessen Anteil.
///
/// Ohne Bindung wird das Projekt ab dem Workspace-Root der Sandbox erkannt. Die
/// Projekt-Marker kommen aus [`crate::provider::resolved_config`]
/// (Live-Config, Config-Dienst); ist keine Config auflösbar, gelten die
/// Standard-Marker. Ein als isoliert markierter Ordner wird dann abgelehnt,
/// weil sein Anteil ohne Root-Space nicht bestimmbar ist.
///
/// # Errors
/// - [`OpError::NotAvailable`]: das Projektgedächtnis ist nicht verfügbar.
/// - [`OpError::Execution`]: Projekt-Erkennung oder das Anlegen des
///   Projekt-Homes schlug fehl.
fn project_memories_root(ctx: &OpContext) -> Result<PathBuf, OpError> {
    if let Some(scope) = project_memory::resolve(ctx)? {
        scope.prepare_part()?;
        let project_home = &scope.home().project_home;
        project_home.ensure().map_err(|error| {
            OpError::Execution(format!("Projekt-Home anlegen fehlgeschlagen: {error}"))
        })?;
        return Ok(project_home.memories_dir());
    }
    let markers = crate::provider::resolved_config(ctx)
        .ok()
        .and_then(|config| config.harness.project_root_markers.clone())
        .unwrap_or_default();
    let cwd = ctx.sandbox().workspace().canonical_root();
    let project = harw_home::discover_project(cwd, &markers).map_err(|error| {
        OpError::Execution(format!("Projekt-Erkennung fehlgeschlagen: {error}"))
    })?;
    refuse_marked_folder(&project.root, cwd)?;
    let project_home = harw_home::ProjectHome::at(&project);
    project_home.ensure().map_err(|error| {
        OpError::Execution(format!("Projekt-Home anlegen fehlgeschlagen: {error}"))
    })?;
    Ok(project_home.memories_dir())
}

/// Lehnt einen Ordner ab, der selbst oder über dem ein Marker eines isolierten
/// Projekts liegt. Auch ein nicht prüfbarer Marker zählt.
///
/// # Errors
/// [`OpError::NotAvailable`].
fn refuse_marked_folder(project_root: &Path, cwd: &Path) -> Result<(), OpError> {
    let marked = std::iter::once(project_root)
        .chain(cwd.ancestors())
        .map(|folder| {
            folder
                .join(harw_home::project_dir_name())
                .join("state")
                .join("project-id")
        })
        .any(|marker| {
            !matches!(
                fs::symlink_metadata(marker),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            )
        });
    if marked {
        return Err(OpError::NotAvailable(project_memory::unavailable_text(
            "the folder is marked as an isolated project, but this session has no root space",
        )));
    }
    Ok(())
}

/// Wie [`project_memories_root`], aber `None` für eine Wurzel, die sich nicht
/// auflösen lässt. Ein nicht verfügbares Projektgedächtnis bleibt ein Fehler.
///
/// # Errors
/// [`OpError::NotAvailable`].
fn optional_project_root(ctx: &OpContext) -> Result<Option<PathBuf>, OpError> {
    match project_memories_root(ctx) {
        Ok(root) => Ok(Some(root)),
        Err(error @ OpError::NotAvailable(_)) => Err(error),
        Err(_) => Ok(None),
    }
}

/// Löst `<root-space>/profiles/<profil>/memories` des an die Sitzung
/// gebundenen Root-Space auf (Contract §2, Design §2).
///
/// # Beschreibung
/// Root-Space und Profil kommen aus der Bindung
/// ([`crate::config_util::bound_home`]); es gibt bewusst keinen Rückfall auf
/// `HARW_HOME`, `~/.harw` oder das aktive Profil des Prozesses. Ein isoliertes
/// Projekt schreibt nie dorthin und bekommt die Wurzel darum nicht.
///
/// # Errors
/// - [`OpError::NotAvailable`]: an die Sitzung ist kein Root-Space gebunden
///   oder das Projektgedächtnis ist nicht verfügbar.
/// - [`OpError::InvalidArguments`]: das Projekt ist isoliert.
fn global_memories_root(ctx: &OpContext) -> Result<PathBuf, OpError> {
    if project_memory::resolve(ctx)?.is_some_and(|scope| scope.is_isolated()) {
        return Err(refuse_isolated("globaler Scope"));
    }
    Ok(crate::config_util::bound_home(ctx)?
        .profile_dir
        .join("memories"))
}

/// Die `[memory]`-Einstellungen des Aufrufers; ohne auflösbare Konfiguration
/// gelten die Vorgaben (= bisheriges Verhalten).
fn memory_settings(ctx: &OpContext) -> harw_config::MemorySection {
    crate::provider::resolved_config(ctx)
        .map(|config| config.harness.memory.clone())
        .unwrap_or_default()
}

/// Baut die Job-Payload für `op` mit Frist und Verfallsfenster aus
/// `settings`; die Wurzeln setzt der Aufrufer.
fn maintenance_spec(
    op: MemoryMaintenanceOp,
    deadline_secs: u64,
    settings: &harw_config::MemorySection,
) -> MemoryMaintenanceSpec {
    let mut spec = MemoryMaintenanceSpec::new(op, deadline_secs);
    spec.max_unused_days = i64::from(settings.max_unused_days);
    spec
}

/// Trennt `--project`/`--global` aus `tokens`, liefert die verbleibenden
/// positionalen Tokens zusammen mit dem gewählten [`FactScope`].
///
/// # Errors
/// [`OpError::InvalidArguments`], wenn beide Flags gleichzeitig angegeben
/// werden (widersprüchliche Flags).
fn parse_memory_scope_flags(
    tokens: &[String],
    default_scope: FactScope,
) -> Result<(Vec<String>, FactScope), OpError> {
    let mut positional = Vec::new();
    let mut scope: Option<FactScope> = None;
    for token in tokens {
        match token.as_str() {
            "--project" => set_memory_scope_flag(&mut scope, FactScope::Project)?,
            "--global" => set_memory_scope_flag(&mut scope, FactScope::Global)?,
            other => positional.push(other.to_owned()),
        }
    }
    Ok((positional, scope.unwrap_or(default_scope)))
}

fn set_memory_scope_flag(slot: &mut Option<FactScope>, value: FactScope) -> Result<(), OpError> {
    match slot {
        Some(existing) if *existing != value => Err(OpError::InvalidArguments(
            "widersprüchliche Scope-Flags: nur eines von --project/--global ist erlaubt".to_owned(),
        )),
        _ => {
            *slot = Some(value);
            Ok(())
        }
    }
}

/// Kürzt `text` auf höchstens [`DESCRIPTION_MAX_CHARS`] Unicode-Zeichen für
/// `Fact::description`, mit angehängtem `…` bei Kürzung.
fn truncate_description(text: &str) -> String {
    if text.chars().count() <= DESCRIPTION_MAX_CHARS {
        return text.to_owned();
    }
    let cut = text
        .char_indices()
        .nth(DESCRIPTION_MAX_CHARS)
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    format!("{}…", &text[..cut])
}

/// Findet einen freien oder inhaltlich identischen Fakt-Namen ausgehend von
/// `base` (bereits per [`slugify`] gebildet).
///
/// # Beschreibung
/// Existiert unter `base` noch kein Fakt, oder existiert einer mit
/// identischem `body`, wird `base` selbst zurückgegeben (Idempotenz: das
/// erneute Aufzeichnen desselben Texts aktualisiert denselben Fakt). Existiert
/// ein **anderer** Fakt unter diesem Namen, wird `base-2`, `base-3`, …
/// versucht.
///
/// # Errors
/// [`OpError::Execution`], wenn binnen 50 Versuchen kein passender Name
/// gefunden wurde, oder das Lesen eines Kandidaten fehlschlägt.
fn unique_slug(store: &FactStore, base: &str, body: &str) -> Result<String, OpError> {
    let mut candidate = base.to_owned();
    for suffix in 2u32..=50 {
        match store
            .read(&candidate)
            .map_err(|error| OpError::Execution(format!("Fakt lesen fehlgeschlagen: {error}")))?
        {
            None => return Ok(candidate),
            // `FactStore::write` (harw-memory/src/facts.rs::to_markdown) hängt
            // an jeden nicht-leeren Body genau einen abschließenden
            // Zeilenumbruch an, bevor er auf die Platte geschrieben wird — ein
            // zurückgelesener `body` trägt diesen also immer, während der hier
            // übergebene `body` (frisch getrimmter Eingabetext aus
            // `record_fact`) ihn nie trägt. Ohne den Vergleich davon zu lösen,
            // würde derselbe erneut aufgezeichnete Text nie als „identisch"
            // erkannt und bekäme bei jedem Aufruf einen neuen Suffix statt
            // denselben Fakt zu aktualisieren.
            Some(existing)
                if existing.body.trim_end_matches('\n') == body.trim_end_matches('\n') =>
            {
                return Ok(candidate);
            }
            Some(_) => candidate = format!("{base}-{suffix}"),
        }
    }
    Err(OpError::Execution(format!(
        "kein freier Fakt-Name für '{base}' gefunden (50 Kollisionen)"
    )))
}

/// `/memory record <text…> [--project|--global]`. Default `--project`.
fn record_dispatch(ctx: &OpContext, tail: &[String]) -> Result<OpOutput, OpError> {
    let (positional, scope) = parse_memory_scope_flags(tail, FactScope::Project)?;
    if positional.is_empty() {
        return Err(OpError::InvalidArguments(
            "/memory record <text…> [--project|--global] braucht Text".to_owned(),
        ));
    }
    let text = positional.join(" ");
    record_fact(ctx, scope, &text)
}

/// Schreibt `text` als [`Fact`] in den `scope`-Wurzel-Speicher.
///
/// Hat das Projekt eine Kennung, vermerkt der Fakt sie als Herkunft, auch im
/// globalen Scope.
///
/// # Errors
/// - [`OpError::InvalidArguments`]: `text` ist (nach Trimmen) leer, oder
///   `scope` ist Global in einem isolierten Projekt.
/// - [`OpError::NotAvailable`]: `scope` ist Global, aber an die Sitzung ist
///   kein Root-Space gebunden; oder aus dieser Unterhaltung darf nicht gelernt
///   werden ([`MemoryScope::ensure_learnable`]).
/// - [`OpError::Execution`]: Projekt-Erkennung, Öffnen oder Schreiben des
///   [`FactStore`] schlug fehl.
fn record_fact(ctx: &OpContext, scope: FactScope, text: &str) -> Result<OpOutput, OpError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(OpError::InvalidArguments(
            "/memory record <text…> [--project|--global] braucht Text".to_owned(),
        ));
    }
    let memory = project_memory::resolve_learnable(ctx)?;
    let isolated = memory.is_some_and(|memory| memory.is_isolated());
    if isolated && scope == FactScope::Global {
        return Err(refuse_isolated("--global"));
    }
    let root = match scope {
        FactScope::Project => project_memories_root(ctx)?,
        FactScope::Global => global_memories_root(ctx)?,
    };
    let settings = memory_settings(ctx);
    let mut store = FactStore::open(&root, scope)
        .map_err(|error| {
            OpError::Execution(format!("Fakt-Speicher öffnen fehlgeschlagen: {error}"))
        })?
        .with_limits(harw_memory::FactLimits {
            max_facts: settings.max_facts,
            max_body_bytes: settings.max_body_bytes,
        });
    if let Some(label) = memory.and_then(|memory| memory.fact_origin()) {
        store = store.with_origin(label);
    }
    // Globale Wurzel: gegen gleichzeitige Konsolidierung/Promotion/Schreiber
    // sperren (Lock bleibt bis zum Ende dieser Funktion gehalten).
    let _global_lock = match scope {
        FactScope::Global => Some(lock_root(&root, Deadline::default_deletion())?),
        FactScope::Project => None,
    };
    let base = slugify(trimmed);
    let name = unique_slug(&store, &base, trimmed)?;
    let now = time::OffsetDateTime::now_utc();
    let fact = Fact {
        name: name.clone(),
        description: truncate_description(trimmed),
        fact_type: FactType::Fact,
        scope,
        created: now,
        updated: now,
        confidence: 1.0,
        sources: Vec::new(),
        tags: Vec::new(),
        body: trimmed.to_owned(),
    };
    store
        .write(&fact)
        .map_err(|error| OpError::Execution(format!("Fakt schreiben fehlgeschlagen: {error}")))?;
    // Der Pfad des Anteils enthält dessen Kennung.
    let place = if isolated {
        "isoliertes Projektgedächtnis".to_owned()
    } else {
        root.display().to_string()
    };
    Ok(OpOutput::from(format!(
        "Fakt '{name}' aufgezeichnet ({scope}, {place})."
    )))
}

/// `/memory recall <stichwort…>` — durchsucht Projekt- und Global-Wurzel,
/// Projekt zuerst (Design §4), und zeigt je Treffer die Herkunft. Eine
/// Wurzel, die nicht geöffnet werden kann (z. B. kein Projekt erkennbar oder
/// kein Root-Space gebunden), wird stillschweigend übersprungen statt die
/// gesamte Suche fehlschlagen zu lassen — die jeweils andere Wurzel bleibt
/// durchsuchbar. Ein isoliertes Projekt sucht über [`render_isolated_recall`].
///
/// # Errors
/// - [`OpError::InvalidArguments`]: keine Suchbegriffe angegeben.
/// - [`OpError::NotAvailable`]: das Projektgedächtnis ist nicht verfügbar.
fn render_fact_recall(ctx: &OpContext, tail: &[String]) -> Result<OpOutput, OpError> {
    if tail.is_empty() {
        return Err(OpError::InvalidArguments(
            "/memory recall <stichwort…> braucht mindestens einen Suchbegriff".to_owned(),
        ));
    }
    let keywords: Vec<&str> = tail.iter().map(String::as_str).collect();
    let memory = project_memory::resolve(ctx)?;
    if let Some(memory) = memory.filter(MemoryScope::is_isolated) {
        return render_isolated_recall(ctx, memory, &keywords);
    }
    let released = match memory {
        Some(memory) => released_recall(ctx, memory, &keywords, FOREIGN_RECALL_LIMIT),
        None => ReleasedHits::default(),
    };
    let notice = released.notice.as_str();
    let mut hits: Vec<(FactScope, Fact)> = Vec::new();

    if let Some(root) = optional_project_root(ctx)?
        && let Ok(store) = FactStore::open(&root, FactScope::Project)
        && let Ok(found) = store.search(&keywords, RECALL_LIMIT)
    {
        hits.extend(found.into_iter().map(|fact| (FactScope::Project, fact)));
    }
    // Der Zustand ist oben geprüft; hier fehlt höchstens der Root-Space.
    if let Ok(root) = global_memories_root(ctx)
        && let Ok(store) = FactStore::open(&root, FactScope::Global)
        && let Ok(found) = store.search(&keywords, RECALL_LIMIT)
    {
        hits.extend(found.into_iter().map(|fact| (FactScope::Global, fact)));
    }

    if let Some(memory) = memory.filter(|_| !released.facts.is_empty()) {
        memory.check_current()?;
    }
    let count = hits.len() + released.facts.len();
    if count == 0 {
        return Ok(OpOutput::from(join_notice(
            format!("Keine Treffer für: {}", tail.join(" ")),
            notice,
        )));
    }
    let mut buf = format!("{count} Treffer:\n");
    for (scope, fact) in &hits {
        push_hit(&mut buf, &scope.to_string(), fact);
    }
    for fact in &released.facts {
        push_hit(&mut buf, RELEASED_SOURCE, fact);
    }
    buf.push_str(notice);
    Ok(OpOutput::from(buf))
}

fn push_hit(buf: &mut String, source: &str, fact: &Fact) {
    buf.push_str(&format!(
        "· [{source}] {} — {}\n  {}\n",
        fact.name,
        fact.description,
        fact.body.trim()
    ));
}

/// Hängt einen Hinweis als eigene Zeile an.
fn join_notice(text: String, notice: &str) -> String {
    if notice.is_empty() {
        text
    } else {
        format!("{text}\n{notice}")
    }
}

/// Herkunft eines Treffers aus dem freigegebenen Anteil eines anderen Projekts.
const RELEASED_SOURCE: &str = "freigegebenes Projekt";

/// Was `recall` aus freigegebenen Anteilen anderer Projekte zeigt.
#[derive(Default)]
struct ReleasedHits {
    facts: Vec<Fact>,
    /// Hinweiszeilen, jede mit Zeilenende; nennen keine Quelle.
    notice: String,
}

/// Durchsucht die freigegebenen Anteile, höchstens `room` Treffer.
///
/// # Beschreibung
/// Vor dem ersten Treffer einer Quelle steht [`ReleasedDelivery::admit`], dann
/// der Leser-Eintrag; scheitert eines davon, zählt sie als nicht verfügbar. Ohne
/// den Dienst wird nichts gelesen und kein Leser verzeichnet.
///
/// Der Aufrufer prüft danach mit [`MemoryScope::check_current`], bevor er die
/// Treffer zeigt.
fn released_recall(
    ctx: &OpContext,
    memory: MemoryScope<'_>,
    keywords: &[&str],
    room: usize,
) -> ReleasedHits {
    let home = memory.home();
    let sources = &home.memory.reads().sources;
    let mut unavailable = home.memory.unavailable_sources().len();
    let mut hits = ReleasedHits::default();
    if sources.is_empty() && unavailable == 0 {
        return hits;
    }
    let Some(delivery) = ctx.service::<Arc<dyn ReleasedDelivery>>() else {
        hits.notice =
            "Hinweis: freigegebene Projektquellen sind hier nicht enthalten.\n".to_owned();
        return hits;
    };
    let parts = ProjectPartStore::new(harw_home::project_parts_dir(&home.profile_dir));
    let own = home
        .memory
        .project()
        .and_then(|project| ProjectId::parse(project.as_str()).ok());
    let mut cut = false;
    for source in sources {
        let found = own.as_ref().and_then(|own| {
            let part = PartId::parse(source.part.as_str()).ok()?;
            let own_area = (!memory.is_isolated()).then_some(own);
            let facts = search_released(&parts, &part, source, own_area, keywords)?;
            Some((own, part, facts))
        });
        let Some((own, part, facts)) = found else {
            unavailable += 1;
            continue;
        };
        if facts.is_empty() {
            continue;
        }
        let left = room.saturating_sub(hits.facts.len());
        if left == 0 {
            cut = true;
            break;
        }
        let session = ctx.session_id().as_str();
        if delivery.admit(session, source).is_err()
            || parts.record_reader(&part, session, own).is_err()
        {
            unavailable += 1;
            continue;
        }
        cut |= facts.len() > left;
        hits.facts.extend(facts.into_iter().take(left));
    }
    if cut {
        hits.notice.push_str(&cut_notice());
    }
    if unavailable > 0 {
        hits.notice.push_str(&format!(
            "Hinweis: nicht verfügbare freigegebene Projektquellen: {unavailable}.\n"
        ));
    }
    hits
}

/// Fakten des Anteils und, mit `reading`, die des Leserbereichs, den dieses
/// Projekt dort schon hat. `None`, wenn die Quelle nicht lesbar ist.
fn search_released(
    parts: &ProjectPartStore,
    part: &PartId,
    source: &harw_home::ReleasedSource,
    reading: Option<&ProjectId>,
    keywords: &[&str],
) -> Option<Vec<Fact>> {
    let record = parts.load(part).ok()??;
    if record.state() != PartState::Active
        || record.project().as_str() != source.project.as_str()
        || source.root != parts.part_dir(part)
    {
        return None;
    }
    let search = |root: &Path| {
        search_foreign(&root.join("memories"), FactScope::Project, keywords, |_| {
            true
        })
        .ok()
    };
    let mut found = search(&source.root)?;
    if let Some(reading) = reading
        && record
            .readers()
            .iter()
            .any(|reader| reader.project() == reading)
    {
        found.extend(search(&parts.reader_area(part, reading).ok()?)?);
    }
    Some(found)
}

fn cut_notice() -> String {
    format!(
        "Hinweis: gekürzt, höchstens {FOREIGN_RECALL_LIMIT} Treffer von außerhalb des \
         Projekts.\n"
    )
}

/// Durchsucht eine fremde Fakt-Wurzel, ohne dort etwas anzulegen. Eine
/// fehlende Wurzel hat keine Treffer.
///
/// `allows` filtert nach Herkunft, bevor gekürzt wird.
fn search_foreign(
    root: &Path,
    scope: FactScope,
    keywords: &[&str],
    allows: impl Fn(&Origin) -> bool,
) -> MemoryResult<Vec<Fact>> {
    let store = match FactStore::open_existing(root, scope) {
        Ok(store) => store,
        Err(MemoryError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let mut found = store.search(keywords, usize::MAX)?;
    found.retain(|fact| allows(&store.origin_of(fact, |_| false)));
    // Einer mehr als gezeigt wird, damit die Kürzung sichtbar bleibt.
    found.truncate(FOREIGN_RECALL_LIMIT + 1);
    Ok(found)
}

/// `/memory recall` eines isolierten Projekts.
///
/// # Beschreibung
/// Zuerst die eigenen Fakten. Danach, nur soweit die Leserechte es erlauben,
/// belegte Fakten des gemeinsamen Gedächtnisses, die der vertrauten
/// gewöhnlichen Projekte und die freigegebener Anteile ([`released_recall`]),
/// zusammen höchstens [`FOREIGN_RECALL_LIMIT`]. Fremde Fakten werden nur
/// gelesen. Zurückgehaltene Einträge kommen in keiner Zahl und keinem Hinweis
/// vor.
///
/// # Errors
/// - [`OpError::NotAvailable`]: der aufgelöste Kontext gilt nicht mehr.
/// - [`OpError::Execution`]: die eigenen Fakten sind nicht lesbar.
fn render_isolated_recall(
    ctx: &OpContext,
    memory: MemoryScope<'_>,
    keywords: &[&str],
) -> Result<OpOutput, OpError> {
    memory.check_current()?;
    let own_root = project_memories_root(ctx)?;
    let own = FactStore::open(&own_root, FactScope::Project)
        .and_then(|store| store.search(keywords, RECALL_LIMIT))
        .map_err(|error| {
            OpError::Execution(format!("Projekt-Fakten lesen fehlgeschlagen: {error}"))
        })?;

    let home = memory.home();
    let reads = home.memory.reads();
    let mut foreign: Vec<(String, Fact)> = Vec::new();
    let mut unreadable: Vec<String> = Vec::new();
    if reads.general || reads.project_entries {
        let root = home.profile_dir.join("memories");
        match search_foreign(&root, FactScope::Global, keywords, |origin| {
            memory.allows(origin)
        }) {
            Ok(found) => {
                foreign.extend(found.into_iter().map(|fact| ("gemeinsam".to_owned(), fact)));
            }
            Err(_) => unreadable.push("gemeinsames Gedächtnis".to_owned()),
        }
    }
    if reads.project_entries {
        match harw_home::trusted_ordinary_roots(&home.home) {
            Ok(roots) => {
                for root in roots
                    .iter()
                    .filter(|root| *root != home.memory.project_root())
                {
                    let name = root.file_name().map_or_else(
                        || "Projekt".to_owned(),
                        |name| format!("Projekt {}", name.to_string_lossy()),
                    );
                    let memories = root.join(harw_home::project_dir_name()).join("memories");
                    match search_foreign(&memories, FactScope::Project, keywords, |_| true) {
                        Ok(found) => {
                            foreign.extend(found.into_iter().map(|fact| (name.clone(), fact)));
                        }
                        Err(_) => unreadable.push(name),
                    }
                }
            }
            Err(_) => unreadable.push("andere Projekte".to_owned()),
        }
    }
    let cut = foreign.len() > FOREIGN_RECALL_LIMIT;
    foreign.truncate(FOREIGN_RECALL_LIMIT);
    let room = FOREIGN_RECALL_LIMIT - foreign.len();
    let released = released_recall(ctx, memory, keywords, room);
    if !released.facts.is_empty() {
        memory.check_current()?;
    }
    foreign.extend(
        released
            .facts
            .into_iter()
            .map(|fact| (RELEASED_SOURCE.to_owned(), fact)),
    );

    let count = own.len() + foreign.len();
    let mut buf = if count == 0 {
        format!("Keine Treffer für: {}\n", keywords.join(" "))
    } else {
        format!("{count} Treffer:\n")
    };
    for fact in &own {
        push_hit(&mut buf, FactScope::Project.as_str(), fact);
    }
    for (source, fact) in &foreign {
        push_hit(&mut buf, source, fact);
    }
    if cut && !released.notice.contains(&cut_notice()) {
        buf.push_str(&cut_notice());
    }
    if !unreadable.is_empty() {
        buf.push_str(&format!(
            "Hinweis: nicht lesbar: {}.\n",
            unreadable.join(", ")
        ));
    }
    buf.push_str(&released.notice);
    Ok(OpOutput::from(buf))
}

/// `/memory forget <name>` — löscht `<name>` aus Projekt und Global, wo
/// immer er existiert (Design §6, §7 „Löschen ist immer möglich und
/// vollständig"). Ein isoliertes Projekt löscht nur im eigenen Anteil.
///
/// # Errors
/// [`OpError::InvalidArguments`]: kein Name angegeben, oder in keiner Wurzel
/// gefunden.
/// [`OpError::NotAvailable`]: das Projektgedächtnis ist nicht verfügbar oder
/// geändert, oder der Job-Store gehört nicht zum isolierten Projekt.
/// [`OpError::Execution`]: Löschen in einer erreichbaren Wurzel schlug fehl
/// (Wurzeln, die gar nicht auflösbar sind — etwa Global ohne gebundenen
/// Root-Space —, werden wie bei `recall` übersprungen).
fn forget_fact(ctx: &OpContext, tail: &[String]) -> Result<OpOutput, OpError> {
    let Some(name) = tail.first() else {
        return Err(OpError::InvalidArguments(
            "/memory forget <name>".to_owned(),
        ));
    };
    let spec = forget_spec(ctx, name)?;
    enqueue_memory_maintenance(ctx, &spec)
}

/// Prüft den Projektkontext und baut die Payload von [`forget_fact`].
fn forget_spec(ctx: &OpContext, name: &str) -> Result<MemoryMaintenanceSpec, OpError> {
    let memory = project_memory::resolve(ctx)?;
    if let Some(memory) = &memory {
        memory.check_current()?;
        memory.job_ledger_ok(ctx)?;
    }
    let settings = memory_settings(ctx);
    let mut spec = maintenance_spec(
        MemoryMaintenanceOp::Forget {
            name: name.to_owned(),
        },
        settings.forget_deadline_secs,
        &settings,
    );
    if memory.is_some_and(|memory| memory.is_isolated()) {
        spec.project_root = Some(project_memories_root(ctx)?);
    } else {
        spec.project_root = optional_project_root(ctx)?;
        spec.global_root = global_memories_root(ctx).ok();
    }
    Ok(spec)
}

/// Kern von [`forget_fact`] mit Frist: erst prüfen (wo existiert der Fakt?),
/// dann alle betroffenen Wurzeln sperren, Frist erneut prüfen und erst
/// danach löschen. Läuft die Frist vorher ab (auch beim Warten auf den
/// Lock), bleibt alles unverändert und der Fehler nennt den Fristablauf.
pub(crate) fn forget_with_deadline(
    project_root: Option<PathBuf>,
    global_root: Option<PathBuf>,
    name: &str,
    deadline: Deadline,
) -> Result<OpOutput, OpError> {
    let mut targets: Vec<(&'static str, PathBuf, FactStore)> = Vec::new();
    for (label, root, scope) in [
        ("Projekt", project_root, FactScope::Project),
        ("Global", global_root, FactScope::Global),
    ] {
        let Some(root) = root else { continue };
        let Ok(store) = FactStore::open(&root, scope) else {
            continue;
        };
        let present = store.read(name).map_err(|error| {
            OpError::Execution(format!("Fakt lesen fehlgeschlagen ({label}): {error}"))
        })?;
        if present.is_some() {
            targets.push((label, root, store));
        }
    }
    let mut deleted_from = Vec::new();
    if !targets.is_empty() {
        deadline
            .check("forget-validate")
            .map_err(|error| OpError::Execution(error.to_string()))?;
        let mut locks = Vec::new();
        for (_, root, _) in &targets {
            locks.push(lock_root(root, deadline.clone())?);
        }
        // Commit-Punkt: ab hier wird vollständig gelöscht.
        deadline
            .check("forget-commit")
            .map_err(|error| OpError::Execution(error.to_string()))?;
        for (label, _, store) in &targets {
            if store.delete(name).map_err(|error| {
                OpError::Execution(format!("Fakt löschen fehlgeschlagen ({label}): {error}"))
            })? {
                deleted_from.push(*label);
            }
        }
        drop(locks);
    }

    if deleted_from.is_empty() {
        Err(OpError::InvalidArguments(format!(
            "/memory forget: kein Fakt '{name}' gefunden"
        )))
    } else {
        Ok(OpOutput::from(format!(
            "Fakt '{name}' gelöscht ({}).",
            deleted_from.join(", ")
        )))
    }
}

// ── Brücke Fakt → Thema (Runde 4 D4) ───────────────────────────────────────

/// Flags von `/memory promote`.
const PROMOTE_FLAGS: &[FlagSpec] = &[
    FlagSpec::switch("project"),
    FlagSpec::switch("global"),
    FlagSpec::value("slug"),
    FlagSpec::switch("to-global"),
];

/// Grammatik von `/memory promote`.
const PROMOTE_USAGE: &str = "/memory promote <fact-id> [--project|--global] [--slug <slug>] | /memory promote --to-global <fact-id>";

/// Nimmt den Konsolidierungs-Lock an `root` (wartet bis `deadline`).
///
/// # Errors
/// [`OpError::Execution`], wenn der Lock bis zum Fristablauf belegt bleibt
/// oder nicht angelegt werden kann.
fn lock_root(
    root: &Path,
    deadline: Deadline,
) -> Result<harw_memory::consolidation::ConsolidationLock, OpError> {
    harw_memory::consolidation::ConsolidationLock::acquire_until(root, deadline).map_err(|error| {
        OpError::Execution(format!(
            "Gedächtnis-Wurzel gesperrt (Konsolidierung/Schreiber läuft): {error}"
        ))
    })
}

/// `/memory promote --to-global <fact-id>` — kopiert einen Projekt-Fakt in
/// den globalen Scope (Herkunft `promoted_from:`), siehe
/// [`harw_memory::promote::promote_fact_to_global`]. Absolute Pfade,
/// repo-spezifische Verweise und Geheimnisse werden abgelehnt. Nicht zu
/// verwechseln mit `/memory promote <fact-id>` (Palace-Thema).
///
/// # Errors
/// [`OpError::InvalidArguments`] bei Grammatik/unbekanntem/abgelehntem Fakt und
/// in einem isolierten Projekt;
/// [`OpError::NotAvailable`] ohne gebundenen Root-Space;
/// [`OpError::Execution`] bei Frist-/Lock-/I/O-Fehlern.
fn promote_to_global(ctx: &OpContext, args: &KnowledgeArgs) -> Result<OpOutput, OpError> {
    if args.switch("project") || args.switch("global") || args.value("slug").is_some() {
        return Err(OpError::InvalidArguments(
            "--to-global ist nicht mit --project/--global/--slug kombinierbar".to_owned(),
        ));
    }
    let [fact_id] = args.positionals() else {
        return Err(OpError::InvalidArguments(PROMOTE_USAGE.to_owned()));
    };
    if project_memory::resolve(ctx)?.is_some_and(|memory| memory.is_isolated()) {
        return Err(refuse_isolated("--to-global"));
    }
    let project_root = project_memories_root(ctx)?;
    let global_root = global_memories_root(ctx)?;
    let label = project_root
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .map_or_else(
            || "project".to_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
    let settings = memory_settings(ctx);
    let mut spec = maintenance_spec(
        MemoryMaintenanceOp::PromoteToGlobal {
            name: fact_id.clone(),
        },
        settings.promote_deadline_secs,
        &settings,
    );
    spec.project_root = Some(project_root);
    spec.global_root = Some(global_root);
    spec.project_label = label;
    enqueue_memory_maintenance(ctx, &spec)
}

/// `/memory promote <fact-id> [--project|--global] [--slug <slug>]`.
///
/// # Beschreibung
/// Sucht den Fakt im gewählten Scope bzw. ohne Flag erst im Projekt, dann
/// global, und übergibt ihn an [`promote_fact`]. Nicht auflösbare Wurzeln
/// (etwa Global ohne gebundenen Root-Space) werden wie bei `recall`
/// übersprungen. Das Thema übernimmt die belegte Herkunft des Fakts. Ein
/// isoliertes Projekt übernimmt nur eigene Fakten in den eigenen
/// Wissensspeicher. Meldet nach Erfolg das Knowledge-Ereignis
/// `palace`/`topic/<slug>`.
///
/// # Errors
/// - [`OpError::InvalidArguments`] — Grammatik, widersprüchliche Flags,
///   unbekannter Fakt, Themen-Konflikt, `--global` im isolierten Projekt.
/// - [`OpError::NotAvailable`] — kein Knowledge-Store im Kontext, oder aus
///   dieser Unterhaltung darf nicht gelernt werden.
/// - [`OpError::Execution`] — Lese-/Schreibfehler.
fn promote_dispatch(ctx: &OpContext, tail: &[String]) -> Result<OpOutput, OpError> {
    let args = KnowledgeArgs::parse(tail, PROMOTE_FLAGS)?;
    let memory = project_memory::resolve_learnable(ctx)?;
    let isolated = memory.is_some_and(|memory| memory.is_isolated());
    if args.switch("to-global") {
        return promote_to_global(ctx, &args);
    }
    let [fact_id] = args.positionals() else {
        return Err(OpError::InvalidArguments(PROMOTE_USAGE.to_owned()));
    };
    let scopes: Vec<FactScope> = match (args.switch("project"), args.switch("global")) {
        (true, true) => {
            return Err(OpError::InvalidArguments(
                "widersprüchliche Scope-Flags: nur eines von --project/--global ist erlaubt"
                    .to_owned(),
            ));
        }
        (false, true) if isolated => return Err(refuse_isolated("--global")),
        (true, false) => vec![FactScope::Project],
        (false, true) => vec![FactScope::Global],
        (false, false) if isolated => vec![FactScope::Project],
        (false, false) => vec![FactScope::Project, FactScope::Global],
    };
    let mut found: Option<(Fact, Origin)> = None;
    for scope in scopes {
        let root = match scope {
            FactScope::Project => optional_project_root(ctx)?,
            // Der Zustand ist oben geprüft; hier fehlt höchstens der Root-Space.
            FactScope::Global => global_memories_root(ctx).ok(),
        };
        let Some(root) = root else { continue };
        let Ok(mut store) = FactStore::open(&root, scope) else {
            continue;
        };
        // Im Projektordner zählt nur ein Label des eigenen Projekts.
        if scope == FactScope::Project
            && let Some(label) = memory.and_then(|memory| memory.fact_origin())
        {
            store = store.with_origin(label);
        }
        if let Some(fact) = store
            .read(fact_id)
            .map_err(|error| OpError::Execution(format!("Fakt lesen fehlgeschlagen: {error}")))?
        {
            let origin = store.origin_of(&fact, |_| false);
            found = Some((fact, origin));
            break;
        }
    }
    let (fact, origin) = found.ok_or_else(|| {
        OpError::InvalidArguments(format!("/memory promote: kein Fakt '{fact_id}' gefunden"))
    })?;
    let mut knowledge = knowledge_store(ctx)?;
    // Der Speicher eines isolierten Projekts ist schon an dessen Herkunft
    // gebunden.
    if memory.is_some() && !isolated {
        knowledge = Arc::new(
            KnowledgeStore::clone(&knowledge).with_write_origin(knowledge_origin_of(&origin)),
        );
    }
    let caller = KnowledgeCaller::from_context(ctx);
    let output = promote_fact(
        &knowledge,
        &caller,
        &fact,
        args.value("slug"),
        jiff::Timestamp::now(),
    )?;
    let id = output
        .data
        .as_ref()
        .and_then(|data| data.get("id"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    publish_knowledge(ctx, AREA_PALACE, id);
    Ok(output)
}

/// `/memory topics` — die eigenen vorläufigen Themen, bei einem isolierten
/// Projekt danach die gemeinsamen, die seine Leserechte zulassen.
///
/// # Errors
/// - [`OpError::NotAvailable`] — kein Knowledge-Store im Kontext oder
///   Projektgedächtnis nicht verfügbar.
/// - Sonst wie [`list_provisional_topics`].
fn topics_dispatch(ctx: &OpContext) -> Result<OpOutput, OpError> {
    let knowledge = knowledge_store(ctx)?;
    let caller = KnowledgeCaller::from_context(ctx);
    let mut topics = collect_topics(&knowledge, &caller, None)?;
    if let Some(memory) = project_memory::resolve(ctx)?.filter(MemoryScope::is_isolated) {
        let filter = memory.origin_filter();
        if filter != OriginFilter::default() {
            let shared = KnowledgeStore::new(&harw_home::knowledge_dir(&memory.home().profile_dir));
            topics.extend(collect_topics(&shared, &caller, Some(&filter))?);
        }
    }
    Ok(render_topics(&topics))
}

/// Ein vorläufiges Thema in der Ausgabe von `/memory topics`.
struct ListedTopic {
    slug: String,
    title: String,
    origin: serde_json::Value,
    /// Aus dem gemeinsamen Wissensspeicher; hier nur lesbar.
    shared: bool,
}

/// `/memory topics` — die `provisional` Themen, die `caller` sehen darf.
///
/// # Beschreibung
/// Liest jede `knowledge/topics/<slug>.md` über [`topic::read`]; nicht
/// lesbare Dateien werden übersprungen (Wartung meldet sie woanders), nur
/// Themen mit Palace-Status `provisional` und für den Aufrufer sichtbarer
/// Sichtbarkeit ([`KnowledgeCaller::can_read`]) erscheinen, sortiert nach
/// Slug.
///
/// # Rückgabe
/// `OpOutput` mit `data = {"topics":[{"slug","title","status","origin"}]}`.
///
/// # Errors
/// [`OpError::Execution`], wenn das Themenverzeichnis existiert, aber nicht
/// gelesen werden kann.
pub fn list_provisional_topics(
    store: &KnowledgeStore,
    caller: &KnowledgeCaller,
) -> Result<OpOutput, OpError> {
    collect_topics(store, caller, None).map(|topics| render_topics(&topics))
}

/// Sammelt die sichtbaren vorläufigen Themen eines Speichers. Mit `shared` ist
/// es der gemeinsame Speicher, und nur die zugelassene Herkunft erscheint.
fn collect_topics(
    store: &KnowledgeStore,
    caller: &KnowledgeCaller,
    shared: Option<&OriginFilter>,
) -> Result<Vec<ListedTopic>, OpError> {
    use harw_knowledge::memory::palace::{PalaceStatus, artifact_status};

    let dir = store.root().join("topics");
    let mut slugs: Vec<String> = Vec::new();
    if dir.is_dir() {
        let entries = fs::read_dir(&dir).map_err(|error| {
            OpError::Execution(format!("Themenverzeichnis lesen fehlgeschlagen: {error}"))
        })?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                continue;
            }
            if let Some(slug) = path.file_stem().and_then(|stem| stem.to_str()) {
                slugs.push(slug.to_owned());
            }
        }
    }
    slugs.sort();
    let mut topics = Vec::new();
    for slug in slugs {
        let read = match shared {
            None => topic::read(store, &slug).map(Some),
            Some(filter) => store.read_artifact_from_origins(
                &store.topic_path(&slug),
                topic::topic_id(&slug),
                ArtifactKind::TopicMemory,
                filter,
            ),
        };
        let Ok(Some(artifact)) = read else {
            continue;
        };
        if artifact_status(&artifact) != PalaceStatus::Provisional
            || !caller.can_read(&artifact.frontmatter.visibility)
        {
            continue;
        }
        let title = artifact
            .frontmatter
            .extra
            .get(harw_knowledge::memory::palace::TITLE_KEY)
            .and_then(serde_json::Value::as_str)
            .unwrap_or(slug.as_str())
            .to_owned();
        let origin = artifact
            .frontmatter
            .extra
            .get(topic::ORIGIN_KEY)
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        topics.push(ListedTopic {
            slug,
            title,
            origin,
            shared: shared.is_some(),
        });
    }
    Ok(topics)
}

/// Text und Nutzlast von `/memory topics`. Der Schlüssel `shared` steht nur bei
/// gemeinsamen Themen.
fn render_topics(topics: &[ListedTopic]) -> OpOutput {
    let lines: Vec<String> = topics
        .iter()
        .map(|topic| {
            let mark = if topic.shared {
                " (gemeinsam, hier nur lesbar)"
            } else {
                ""
            };
            format!("· topic/{} — {}{mark}", topic.slug, topic.title)
        })
        .collect();
    let data: Vec<serde_json::Value> = topics
        .iter()
        .map(|topic| {
            let mut entry = serde_json::json!({
                "slug": topic.slug,
                "title": topic.title,
                "status": harw_knowledge::memory::palace::PalaceStatus::Provisional.label(),
                "origin": topic.origin,
            });
            if topic.shared {
                entry["shared"] = serde_json::Value::Bool(true);
            }
            entry
        })
        .collect();
    let text = if lines.is_empty() {
        "Keine vorläufigen Themen.".to_owned()
    } else {
        format!(
            "{} vorläufige Themen (mit /palace promote übernehmen):\n{}",
            lines.len(),
            lines.join("\n")
        )
    };
    OpOutput {
        text,
        data: Some(serde_json::json!({ "topics": data })),
    }
}

/// Kern der Brücke Fakt → Thema (testbar ohne `OpContext`).
///
/// # Beschreibung
/// Baut über [`topic::from_fact`] einen Vorschlag und schreibt ihn mit
/// [`topic::propose_topic`] als `provisional` Thema in der Sicht des
/// Aufrufers. `slug` überschreibt den aus dem Fakt-Namen abgeleiteten Slug.
///
/// # Rückgabe
/// `OpOutput` mit `data = {"id": "topic/<slug>", "slug", "status":
/// "provisional", "fact"}`.
///
/// # Errors
/// - [`OpError::InvalidArguments`] — Thema existiert bereits (mit Hinweis),
///   leerer Fakt oder ungültiger Slug.
/// - [`OpError::Execution`] — Sperr-/Schreibfehler.
pub fn promote_fact(
    store: &KnowledgeStore,
    caller: &KnowledgeCaller,
    fact: &Fact,
    slug: Option<&str>,
    now: jiff::Timestamp,
) -> Result<OpOutput, OpError> {
    let mut proposal = topic::from_fact(
        &fact.name,
        &fact.description,
        &fact.body,
        &fact.tags,
        &fact.scope.to_string(),
    );
    if let Some(slug) = slug {
        proposal.slug = Some(slug.to_owned());
    }
    let written = topic::propose_topic(store, &proposal, &caller.agent, caller.viewer.clone(), now)
        .map_err(|error| match &error {
            harw_knowledge::KnowledgeError::Io(io)
                if io.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                OpError::InvalidArguments(format!(
                    "{io} — anderen Slug mit --slug wählen oder das bestehende Thema \
                 über /palace promote bzw. direkt pflegen"
                ))
            }
            _ => map_knowledge_error(error),
        })?;
    Ok(OpOutput {
        text: format!(
            "Fakt '{}' → topic/{written} (provisional). Mit /palace promote {written} \
             zu established machen.",
            fact.name
        ),
        data: Some(serde_json::json!({
            "id": format!("topic/{written}"),
            "slug": written,
            "status": "provisional",
            "fact": fact.name,
        })),
    })
}

// ── Konsolidierung (Phase 2, Design §5.3/§6) ────────────────────────────────

/// `/memory consolidate [--project|--global]` (Default `--project`). Ein
/// isoliertes Projekt pflegt nur den eigenen Anteil.
///
/// # Errors
/// - [`OpError::NotAvailable`]: `--global`, aber an die Sitzung ist kein
///   Root-Space gebunden; das Projektgedächtnis ist nicht verfügbar oder
///   geändert; der Job-Store gehört nicht zum isolierten Projekt.
/// - [`OpError::InvalidArguments`]: `--global` in einem isolierten Projekt.
/// - [`OpError::Execution`]: Projekt-Erkennung schlug fehl.
/// - Sonst siehe [`run_consolidate`].
fn consolidate_dispatch(ctx: &OpContext, tail: &[String]) -> Result<OpOutput, OpError> {
    let (_positional, scope) = parse_memory_scope_flags(tail, FactScope::Project)?;
    let spec = consolidate_spec(ctx, scope)?;
    enqueue_memory_maintenance(ctx, &spec)
}

/// Prüft den Projektkontext und baut die Payload von [`consolidate_dispatch`].
fn consolidate_spec(ctx: &OpContext, scope: FactScope) -> Result<MemoryMaintenanceSpec, OpError> {
    if let Some(memory) = project_memory::resolve(ctx)? {
        if memory.is_isolated() && scope == FactScope::Global {
            return Err(refuse_isolated("--global"));
        }
        memory.check_current()?;
        memory.job_ledger_ok(ctx)?;
    }
    let root = match scope {
        FactScope::Project => project_memories_root(ctx)?,
        FactScope::Global => global_memories_root(ctx)?,
    };
    let settings = memory_settings(ctx);
    let maintenance_scope = match scope {
        FactScope::Project => MaintenanceScope::Project,
        FactScope::Global => MaintenanceScope::Global,
    };
    let mut spec = maintenance_spec(
        MemoryMaintenanceOp::Consolidate {
            scope: maintenance_scope,
        },
        settings.consolidate_deadline_secs,
        &settings,
    );
    match scope {
        FactScope::Project => spec.project_root = Some(root),
        FactScope::Global => spec.global_root = Some(root),
    }
    Ok(spec)
}

/// Stößt Phase 2 der Konsolidierung (Design §5.3) an der Fakt-Wurzel `root`
/// an und meldet, was dabei ausgeführt wurde — und was **nicht**.
///
/// # Beschreibung
/// Erwirbt [`harw_memory::consolidation::ConsolidationLock`] an `root`; bei
/// Kontention (eine andere Konsolidierung läuft bereits) wird das ohne
/// Fehler gemeldet. Andernfalls:
/// 1. Liest die Baseline ([`harw_memory::consolidation::ConsolidationBaseline::read`])
///    und den aktuellen Fakten-Bestand, bildet den Diff seit der letzten
///    Baseline.
/// 2. Nimmt alle Kandidaten aus `facts/_incoming/` (`IncomingStore::take_all`).
///    Sind keine vorhanden, endet der Lauf hier — nur der Baseline-Diff wird
///    gemeldet, nichts wird geschrieben.
/// 3. Plant ([`harw_memory::consolidation::plan_consolidation`]) und wendet
///    den **deterministischen** Teil an (`apply_plan`: Duplikate
///    verschmelzen, Kandidaten übernehmen, `MEMORY.md` neu schreiben).
///    `plan.deletions` ist dabei laut Vertrag immer leer — Löschentscheidungen
///    sind Sache des Stewards, nicht dieser Operation.
/// 4. Schreibt die Baseline auf den neuen Fakten-Bestand zurück (§5.3:
///    „Baseline zurücksetzen" — hier als Digest-Manifest statt als
///    git-Commit, siehe `consolidation`-Moduldoku).
/// 5. Baut den `memory-steward`-Auftragstext
///    ([`harw_memory::consolidation::steward_prompt`]) aus Index, Kandidaten,
///    betroffenen Fakten und Baseline-Diff — **ruft den Agenten aber nicht
///    auf**: [`OpContext`] löst ausschließlich Services (`ctx.service::<T>()`)
///    und Werkzeuge auf, es hat keinen Agenten-Runner. Der Bericht macht das
///    ausdrücklich sichtbar, statt die fehlende Ermessens-Entscheidung
///    (Widersprüche auflösen, veraltete Fakten senken/löschen) still zu
///    überspringen.
///
/// # Errors
/// [`OpError::Execution`] bei Lock-/I/O-/Serde-Fehlern der beteiligten
/// [`FactStore`]/`IncomingStore`/`ConsolidationBaseline`-Aufrufe.
pub fn run_consolidate(root: &Path, scope: FactScope) -> Result<OpOutput, OpError> {
    use harw_memory::consolidation::{
        ConsolidationBaseline, ConsolidationLock, apply_plan, plan_consolidation, steward_prompt,
    };
    use harw_memory::{IncomingStore, MemoryError};

    let lock = match ConsolidationLock::try_acquire(root) {
        Ok(lock) => lock,
        Err(MemoryError::LockContention { .. }) => {
            return Ok(OpOutput::from(format!(
                "Konsolidierung ({scope}) übersprungen: Lock bereits belegt (läuft schon, oder ein Absturz liegt < 30 Minuten zurück)."
            )));
        }
        Err(error) => {
            return Err(OpError::Execution(format!(
                "Konsolidierungs-Lock fehlgeschlagen: {error}"
            )));
        }
    };

    let outcome = (|| -> Result<String, OpError> {
        let incoming_store = IncomingStore::open(root).map_err(|error| {
            OpError::Execution(format!("Incoming-Speicher öffnen fehlgeschlagen: {error}"))
        })?;
        let fact_store = FactStore::open(root, scope).map_err(|error| {
            OpError::Execution(format!("Fakt-Speicher öffnen fehlgeschlagen: {error}"))
        })?;

        let baseline = ConsolidationBaseline::read(root).map_err(|error| {
            OpError::Execution(format!("Baseline lesen fehlgeschlagen: {error}"))
        })?;
        let existing_before = fact_store.list().map_err(|error| {
            OpError::Execution(format!("Bestehende Fakten lesen fehlgeschlagen: {error}"))
        })?;
        let changed_since_baseline = baseline.diff(&existing_before);

        let taken = incoming_store.take_all().map_err(|error| {
            OpError::Execution(format!("Kandidaten übernehmen fehlgeschlagen: {error}"))
        })?;
        if taken.is_empty() {
            return Ok(format!(
                "Konsolidierung ({scope}): keine Kandidaten in facts/_incoming/ — nichts zu tun. \
                 {} Fakt(en) seit letzter Baseline geändert.",
                changed_since_baseline.len()
            ));
        }
        let candidate_count = taken.len();

        let plan = plan_consolidation(&existing_before, &taken);
        let affected_names: std::collections::HashSet<&str> = plan
            .merges
            .iter()
            .map(|merge| merge.target.as_str())
            .collect();
        let affected: Vec<Fact> = existing_before
            .into_iter()
            .filter(|fact| affected_names.contains(fact.name.as_str()))
            .collect();
        let merges = plan.merges.len();
        let conflicts = plan.conflicts.len();

        let report = apply_plan(&fact_store, &plan).map_err(|error| {
            OpError::Execution(format!("Plan anwenden fehlgeschlagen: {error}"))
        })?;

        let existing_after = fact_store.list().map_err(|error| {
            OpError::Execution(format!(
                "Fakten nach Anwendung lesen fehlgeschlagen: {error}"
            ))
        })?;
        ConsolidationBaseline::from_facts(&existing_after)
            .write(root)
            .map_err(|error| {
                OpError::Execution(format!("Baseline schreiben fehlgeschlagen: {error}"))
            })?;

        let index = fs::read_to_string(root.join("MEMORY.md")).unwrap_or_default();
        let prompt = steward_prompt(&index, &taken, &affected, &changed_since_baseline);
        let affected_names_display = if affected.is_empty() {
            "keine".to_owned()
        } else {
            affected
                .iter()
                .map(|fact| fact.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };

        Ok(format!(
            "Konsolidierung ({scope}) — deterministischer Teil abgeschlossen:\n\
             · Kandidaten: {candidate_count}\n\
             · Merges: {merges} (betroffene Fakten: {affected_names_display})\n\
             · geschrieben: {} · gelöscht: {}\n\
             · Ungelöste Widersprüche: {conflicts}\n\
             · Fakten seit letzter Baseline geändert: {}\n\n\
             FEHLT: der `memory-steward`-Agentenlauf (Widersprüche auflösen, Confidence-Verfall/Löschung \
             veralteter Fakten, Design §5.3). Dieser Op-Kontext kann keine Subagenten starten — `OpContext` \
             löst ausschließlich Services/Werkzeuge auf, es hat keinen Agenten-Runner. Der fertige \
             Auftragstext für den Steward wurde gebaut ({} Zeichen, enthält Index, Kandidaten, betroffene \
             Fakten und den Baseline-Diff), muss aber von außerhalb dieser Operation an den \
             `memory-steward`-Agenten übergeben werden.",
            report.written,
            report.deleted,
            changed_since_baseline.len(),
            prompt.len(),
        ))
    })();

    let _ = lock.release();
    outcome.map(OpOutput::from)
}

#[cfg(test)]
mod tests {
    use super::{
        MemoryArgs, MemoryOperation, list_provisional_topics, parse_memory_scope_flags,
        promote_fact, truncate_description, unique_slug,
    };
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::testutil::toks;
    use harw_memory::{Fact, FactScope, FactStore, FactType};
    use harw_operations::context::ServiceMap;
    use harw_operations::operation::{CommandVisibility, Surface};
    use harw_operations::{FromRawArgs, OpError, Operation};

    #[test]
    fn from_raw_args_no_tokens_uses_default_sub() -> TestResult {
        let a = MemoryArgs::from_raw_args(&toks(&[])).map_err(ctx("from_raw_args"))?;
        assert!(a.sub.is_none());
        assert!(a.tail.is_empty());
        Ok(())
    }

    #[test]
    fn from_raw_args_captures_sub_and_tail() -> TestResult {
        let a = MemoryArgs::from_raw_args(&toks(&["recall", "popup", "enter"]))
            .map_err(ctx("from_raw_args"))?;
        assert_eq!(a.sub.as_deref(), Some("recall"));
        assert_eq!(a.tail, vec!["popup".to_owned(), "enter".to_owned()]);
        Ok(())
    }

    #[test]
    fn from_raw_args_maintain_has_no_tail() -> TestResult {
        let a = MemoryArgs::from_raw_args(&toks(&["maintain"])).map_err(ctx("from_raw_args"))?;
        assert_eq!(a.sub.as_deref(), Some("maintain"));
        assert!(a.tail.is_empty());
        Ok(())
    }

    #[test]
    fn memory_operation_is_command_only() {
        let surfaces = &MemoryOperation.meta().surfaces;

        assert!(
            !surfaces
                .iter()
                .any(|surface| matches!(surface, Surface::ModelTool { .. }))
        );
        assert!(surfaces.iter().any(|surface| {
            matches!(
                surface,
                Surface::Command {
                    path: "/memory",
                    visibility: CommandVisibility::ChannelParity,
                }
            )
        }));
    }

    #[test]
    fn test_parse_memory_scope_flags_defaults_to_project() -> TestResult {
        let (positional, scope) =
            parse_memory_scope_flags(&toks(&["hallo", "welt"]), FactScope::Project)
                .map_err(ctx("parse_memory_scope_flags"))?;
        assert_eq!(positional, vec!["hallo".to_owned(), "welt".to_owned()]);
        assert_eq!(scope, FactScope::Project);
        Ok(())
    }

    #[test]
    fn test_parse_memory_scope_flags_reads_global() -> TestResult {
        let (positional, scope) =
            parse_memory_scope_flags(&toks(&["hallo", "--global"]), FactScope::Project)
                .map_err(ctx("parse_memory_scope_flags"))?;
        assert_eq!(positional, vec!["hallo".to_owned()]);
        assert_eq!(scope, FactScope::Global);
        Ok(())
    }

    #[test]
    fn test_parse_memory_scope_flags_rejects_conflicting_flags() -> TestResult {
        let result =
            parse_memory_scope_flags(&toks(&["--project", "--global"]), FactScope::Project);
        match result {
            Err(OpError::InvalidArguments(message)) => {
                assert!(message.contains("widersprüchliche"))
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected invalid arguments, got {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn test_parse_memory_scope_flags_repeating_same_flag_is_not_a_conflict() -> TestResult {
        let (_positional, scope) =
            parse_memory_scope_flags(&toks(&["--project", "--project"]), FactScope::Global)
                .map_err(ctx("parse_memory_scope_flags"))?;
        assert_eq!(scope, FactScope::Project);
        Ok(())
    }

    #[test]
    fn test_truncate_description_keeps_short_text_unchanged() {
        assert_eq!(truncate_description("kurz"), "kurz");
    }

    #[test]
    fn test_truncate_description_truncates_long_text_with_ellipsis() {
        let text = "a".repeat(100);
        let truncated = truncate_description(&text);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated.chars().count(), 81);
    }

    fn temp_fact_store(label: &str) -> TestResult<(tempfile::TempDir, FactStore)> {
        let dir = tempfile::Builder::new()
            .prefix(&format!("harw-memory-facts-{label}-"))
            .tempdir()
            .map_err(ctx("tempdir"))?;
        let store = FactStore::open(dir.path(), FactScope::Project).map_err(ctx("open store"))?;
        Ok((dir, store))
    }

    fn sample_fact(name: &str, body: &str) -> Fact {
        let now = time::OffsetDateTime::now_utc();
        Fact {
            name: name.to_owned(),
            description: body.to_owned(),
            fact_type: FactType::Fact,
            scope: FactScope::Project,
            created: now,
            updated: now,
            confidence: 1.0,
            sources: Vec::new(),
            tags: Vec::new(),
            body: body.to_owned(),
        }
    }

    #[test]
    fn test_unique_slug_returns_base_when_free() -> TestResult {
        let (_dir, store) = temp_fact_store("free")?;
        let name = unique_slug(&store, "mein-fakt", "Text A").map_err(ctx("resolve slug"))?;
        assert_eq!(name, "mein-fakt");
        Ok(())
    }

    #[test]
    fn test_unique_slug_returns_base_when_identical_body_already_exists() -> TestResult {
        let (_dir, store) = temp_fact_store("identical")?;
        store
            .write(&sample_fact("mein-fakt", "Text A"))
            .map_err(ctx("seed fact"))?;
        let name = unique_slug(&store, "mein-fakt", "Text A").map_err(ctx("resolve slug"))?;
        assert_eq!(name, "mein-fakt", "identical content re-uses the same slug");
        Ok(())
    }

    #[test]
    fn test_unique_slug_appends_suffix_on_content_collision() -> TestResult {
        let (_dir, store) = temp_fact_store("collision")?;
        store
            .write(&sample_fact("mein-fakt", "Text A"))
            .map_err(ctx("seed fact"))?;
        let name = unique_slug(&store, "mein-fakt", "Text B, komplett anders")
            .map_err(ctx("resolve slug"))?;
        assert_eq!(name, "mein-fakt-2");
        Ok(())
    }

    #[test]
    fn test_record_fact_and_forget_round_trip_via_fact_store_directly() -> TestResult {
        // Deckt den Fakt-Store-Teil des Rundlaufs ab (Schreiben, Lesen,
        // Löschen), ohne Wurzel-Auflösung zu berühren. `project_memories_root`
        // wird bewusst nicht gegen einen echten `$HOME` getestet (siehe
        // `permissions.rs`-Tests für die Begründung); `global_memories_root`
        // liest nur den gebundenen Root-Space und ist unten über
        // `record_global_*` abgedeckt.
        let (_dir, store) = temp_fact_store("round-trip")?;
        let fact = sample_fact("mein-fakt", "Ein Beispieltext für den Fakt-Speicher.");
        store.write(&fact).map_err(ctx("write fact"))?;

        let read_back = store
            .read("mein-fakt")
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("fact must exist"))?;
        // `FactStore::write` normalisiert jeden nicht-leeren Body auf genau
        // einen abschließenden Zeilenumbruch (harw-memory/src/facts.rs::
        // to_markdown) — dieselbe Konvention, die harw-memory's eigener
        // Rundlauf-Test `write_then_read_round_trips_umlauts_and_multiline_body`
        // voraussetzt (dessen Body-Fixture endet bewusst mit `\n`). Der Store
        // ist hier korrekt; diese Zeile erwartete zuvor fälschlich
        // Bytegleichheit ohne diese Normalisierung.
        assert_eq!(read_back.body, format!("{}\n", fact.body));

        let deleted = store.delete("mein-fakt").map_err(ctx("delete"))?;
        assert!(deleted);
        assert!(
            store
                .read("mein-fakt")
                .map_err(ctx("read after delete"))?
                .is_none()
        );
        Ok(())
    }

    // -- Globale Wurzel aus dem gebundenen Root-Space ----------------------

    /// `record --global` schreibt in das Profil des gebundenen Root-Space
    /// (`<root-space>/profiles/default/memories`), nicht nach `HARW_HOME`.
    #[tokio::test]
    async fn record_global_writes_into_the_bound_profile() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let mut services = ServiceMap::new();
        services.insert(crate::config_util::test_home_context(home.path())?);
        let context = crate::knowledge_test_support::op_context(services)?;

        super::memory(
            &context,
            MemoryArgs {
                sub: Some("record".to_owned()),
                tail: toks(&["Bound", "home", "fact", "--global"]),
            },
        )
        .await
        .map_err(ctx("record --global"))?;

        let store = FactStore::open(
            home.path()
                .join("profiles")
                .join("default")
                .join("memories"),
            FactScope::Global,
        )
        .map_err(ctx("open bound global store"))?;
        let found = store.search(&["Bound"], 8).map_err(ctx("search"))?;
        assert!(!found.is_empty(), "fact must land in the bound profile");
        Ok(())
    }

    /// Ohne gebundenen Root-Space schlägt `record --global` geschlossen fehl,
    /// statt in den Root-Space des Prozesses auszuweichen.
    #[tokio::test]
    async fn record_global_without_bound_home_is_not_available() -> TestResult {
        let context = crate::knowledge_test_support::op_context(ServiceMap::new())?;

        let result = super::memory(
            &context,
            MemoryArgs {
                sub: Some("record".to_owned()),
                tail: toks(&["Unbound", "fact", "--global"]),
            },
        )
        .await;

        assert!(
            matches!(result, Err(OpError::NotAvailable(_))),
            "{result:?}"
        );
        Ok(())
    }

    // -- promote_fact (Brücke Fakt → Thema, D4) ----------------------------

    #[test]
    fn promote_fact_writes_a_provisional_topic_with_origin_and_never_overwrites() -> TestResult {
        use harw_knowledge::memory::palace::{PalaceStatus, artifact_status};
        use harw_knowledge::memory::topic;
        use harw_knowledge::{AgentId, VisibilityScope};

        let store = crate::knowledge_test_support::temporary_store("memory-promote")?;
        let caller = crate::knowledge_common::KnowledgeCaller::operator(AgentId::new("operator"));
        let mut fact = sample_fact("deploy-canary", "Deploys laufen immer erst über Canary.");
        fact.description = "Canary vor Deploy".to_owned();
        fact.tags = vec!["ops".to_owned()];
        let now = jiff::Timestamp::UNIX_EPOCH;

        let output = promote_fact(&store, &caller, &fact, None, now).map_err(ctx("promote"))?;
        let data = output.data.ok_or(TestError::Missing("promote data"))?;
        assert_eq!(data["id"], "topic/deploy-canary");
        let written = topic::read(&store, "deploy-canary").map_err(ctx("read topic"))?;
        assert_eq!(artifact_status(&written), PalaceStatus::Provisional);
        assert_eq!(
            written.frontmatter.visibility,
            VisibilityScope::OperatorOnly
        );
        assert_eq!(written.frontmatter.extra["origin"]["kind"], "fact");
        assert_eq!(written.frontmatter.extra["origin"]["id"], "deploy-canary");
        assert_eq!(written.frontmatter.extra["origin"]["detail"], "project");
        assert_eq!(written.frontmatter.extra["origin"]["at"], now.to_string());
        assert_eq!(written.frontmatter.extra["title"], "Canary vor Deploy");
        assert_eq!(
            written.body.trim(),
            "Deploys laufen immer erst über Canary."
        );

        match promote_fact(&store, &caller, &fact, None, now) {
            Err(OpError::InvalidArguments(message)) => {
                assert!(message.contains("--slug"), "{message}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "second promote must conflict, got {other:?}"
                )));
            }
        }
        let renamed = promote_fact(&store, &caller, &fact, Some("Canary Regel"), now)
            .map_err(ctx("promote with slug"))?;
        assert!(
            renamed.text.contains("topic/canary-regel"),
            "{}",
            renamed.text
        );

        // `/memory topics` bietet beide vorläufigen Themen an (Browser).
        let listed = list_provisional_topics(&store, &caller).map_err(ctx("topics"))?;
        let data = listed.data.ok_or(TestError::Missing("topics data"))?;
        assert_eq!(data["topics"].as_array().map(Vec::len), Some(2));
        assert_eq!(data["topics"][0]["slug"], "canary-regel");
        assert_eq!(data["topics"][1]["slug"], "deploy-canary");
        assert_eq!(data["topics"][1]["title"], "Canary vor Deploy");
        assert_eq!(data["topics"][1]["status"], "provisional");
        assert_eq!(data["topics"][1]["origin"]["kind"], "fact");
        // Ein Agent ohne Operator-Sicht sieht die Operator-Themen nicht.
        let agent = crate::knowledge_common::KnowledgeCaller {
            agent: AgentId::new("explorer"),
            viewer: VisibilityScope::SelfOnly,
            identity: None,
        };
        let hidden = list_provisional_topics(&store, &agent).map_err(ctx("topics as agent"))?;
        let data = hidden.data.ok_or(TestError::Missing("agent topics data"))?;
        assert_eq!(data["topics"].as_array().map(Vec::len), Some(0));

        // Danach führt /palace promote das Thema zu established.
        let promoted = crate::palace::run_palace(
            &store,
            &AgentId::new("operator"),
            &toks(&["promote", "deploy-canary"]),
            now,
        )
        .map_err(ctx("palace promote"))?;
        assert!(promoted.text.contains("established"), "{}", promoted.text);
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    // -- run_consolidate ---------------------------------------------------
    //
    // `run_consolidate` nimmt bewusst `&Path`/`FactScope` statt `&OpContext`
    // entgegen (siehe Funktionsdoku) — genau deshalb ist es hier direkt
    // testbar, ohne `harw_home`/Projekt-Erkennung zu berühren (vgl. Kommentar
    // bei `test_record_fact_and_forget_round_trip_via_fact_store_directly`).

    fn tmp_consolidate_root(tag: &str) -> TestResult<tempfile::TempDir> {
        tempfile::Builder::new()
            .prefix(&format!("harw-memory-consolidate-{tag}-"))
            .tempdir()
            .map_err(ctx("tempdir"))
    }

    #[test]
    fn run_consolidate_reports_nothing_to_do_without_candidates() -> TestResult {
        let dir = tmp_consolidate_root("empty")?;
        let out = super::run_consolidate(dir.path(), FactScope::Project)
            .map_err(ctx("run_consolidate"))?;
        assert!(out.text.contains("nichts zu tun"), "text was: {}", out.text);
        assert!(out.text.contains("Fakt(en) seit letzter Baseline geändert"));
        Ok(())
    }

    #[test]
    fn run_consolidate_merges_candidate_into_existing_fact_and_reports_missing_steward()
    -> TestResult {
        let dir = tmp_consolidate_root("merge")?;
        let store =
            FactStore::open(dir.path(), FactScope::Project).map_err(ctx("open fact store"))?;
        let mut existing = sample_fact("tui-approval-arming", "alte Beschreibung");
        existing.sources = vec!["session:old".to_owned()];
        store.write(&existing).map_err(ctx("seed existing fact"))?;

        let incoming = harw_memory::extraction::IncomingStore::open(dir.path())
            .map_err(ctx("open incoming store"))?;
        let mut candidate = sample_fact("tui-approval-arming", "neue Beschreibung");
        candidate.sources = vec!["session:new".to_owned()];
        // Explizit später als `existing.updated`, damit `merge_facts` deterministisch
        // die neuere Beschreibung wählt (siehe `consolidation.rs`s eigene Tests).
        candidate.updated = existing.updated + time::Duration::seconds(1);
        incoming
            .write_candidates(&[candidate])
            .map_err(ctx("write candidate"))?;

        let out = super::run_consolidate(dir.path(), FactScope::Project)
            .map_err(ctx("run_consolidate"))?;

        assert!(out.text.contains("Merges: 1"), "text was: {}", out.text);
        assert!(
            out.text.contains("memory-steward"),
            "muss auf den fehlenden Agentenlauf hinweisen"
        );
        assert!(out.text.contains("FEHLT"));

        // Kandidat wurde konsumiert, Fakt wurde verschmolzen (neuere Beschreibung gewinnt).
        assert!(incoming.list().map_err(ctx("list incoming"))?.is_empty());
        let merged = store
            .read("tui-approval-arming")
            .map_err(ctx("read merged"))?
            .ok_or(TestError::Missing("must exist"))?;
        assert_eq!(merged.description, "neue Beschreibung");

        // Baseline wurde geschrieben und deckt den frisch verschmolzenen Fakt ab.
        let baseline = harw_memory::consolidation::ConsolidationBaseline::read(dir.path())
            .map_err(ctx("read baseline"))?;
        assert!(baseline.digests.contains_key("tui-approval-arming"));

        // Zweiter Lauf ohne neue Kandidaten: nichts zu tun, keine weiteren Änderungen seit Baseline.
        let second = super::run_consolidate(dir.path(), FactScope::Project)
            .map_err(ctx("second run_consolidate"))?;
        assert!(second.text.contains("nichts zu tun"));
        assert!(
            second
                .text
                .contains("0 Fakt(en) seit letzter Baseline geändert")
        );
        Ok(())
    }
}

#[cfg(test)]
mod forget_deadline_tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use std::time::Duration;

    fn store_with(dir: &Path, scope: FactScope) -> TestResult<FactStore> {
        let store = FactStore::open(dir, scope).map_err(ctx("open"))?;
        let now = time::OffsetDateTime::now_utc();
        store
            .write(&Fact {
                name: "kurz".to_owned(),
                description: "d".to_owned(),
                fact_type: FactType::Fact,
                scope,
                created: now,
                updated: now,
                confidence: 1.0,
                sources: Vec::new(),
                tags: Vec::new(),
                body: "x".to_owned(),
            })
            .map_err(ctx("write"))?;
        Ok(store)
    }

    #[test]
    fn expired_deadline_leaves_both_scopes_unchanged() -> TestResult {
        let p = tempfile::tempdir().map_err(ctx("p"))?;
        let g = tempfile::tempdir().map_err(ctx("g"))?;
        let ps = store_with(p.path(), FactScope::Project)?;
        let gs = store_with(g.path(), FactScope::Global)?;
        let res = forget_with_deadline(
            Some(p.path().to_path_buf()),
            Some(g.path().to_path_buf()),
            "kurz",
            Deadline::after(Duration::ZERO),
        );
        match res {
            Err(OpError::Execution(msg)) if msg.contains("Frist") => {}
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        assert!(ps.read("kurz").map_err(ctx("r1"))?.is_some());
        assert!(gs.read("kurz").map_err(ctx("r2"))?.is_some());
        assert!(!p.path().join("consolidation.lock").exists());
        assert!(!g.path().join("consolidation.lock").exists());
        Ok(())
    }

    #[test]
    fn success_path_deletes_in_both_scopes_and_releases_locks() -> TestResult {
        let p = tempfile::tempdir().map_err(ctx("p"))?;
        let g = tempfile::tempdir().map_err(ctx("g"))?;
        let ps = store_with(p.path(), FactScope::Project)?;
        let gs = store_with(g.path(), FactScope::Global)?;
        forget_with_deadline(
            Some(p.path().to_path_buf()),
            Some(g.path().to_path_buf()),
            "kurz",
            Deadline::default_deletion(),
        )
        .map_err(ctx("forget"))?;
        assert!(ps.read("kurz").map_err(ctx("r1"))?.is_none());
        assert!(gs.read("kurz").map_err(ctx("r2"))?.is_none());
        assert!(!g.path().join("consolidation.lock").exists());
        Ok(())
    }

    #[test]
    fn held_lock_until_deadline_aborts_without_deleting() -> TestResult {
        let g = tempfile::tempdir().map_err(ctx("g"))?;
        let gs = store_with(g.path(), FactScope::Global)?;
        let held = harw_memory::consolidation::ConsolidationLock::try_acquire(g.path())
            .map_err(ctx("hold"))?;
        let res = forget_with_deadline(
            None,
            Some(g.path().to_path_buf()),
            "kurz",
            Deadline::after(Duration::from_millis(60)),
        );
        assert!(matches!(res, Err(OpError::Execution(_))));
        assert!(gs.read("kurz").map_err(ctx("r"))?.is_some());
        drop(held);
        Ok(())
    }
}

#[cfg(test)]
mod job_dispatch_tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_job_runtime::{JobKind, JobState, WorkId};
    use harw_operations::context::ServiceMap;
    use harw_session_store::JobStore;

    fn jobs_context() -> TestResult<(tempfile::TempDir, Arc<JobStore>, OpContext)> {
        let state = tempfile::tempdir().map_err(ctx("state"))?;
        let jobs = Arc::new(JobStore::new(state.path()));
        let mut services = ServiceMap::new();
        services.insert(Arc::clone(&jobs));
        let context = crate::knowledge_test_support::op_context(services)?;
        Ok((state, jobs, context))
    }

    fn job_id(out: &OpOutput) -> TestResult<WorkId> {
        let data = out.data.as_ref().ok_or(TestError::Missing("data"))?;
        let id = data["job_id"]
            .as_str()
            .ok_or(TestError::Missing("job_id"))?;
        Ok(WorkId::from_str(id))
    }

    #[test]
    fn forget_and_consolidate_enqueue_a_ready_job_and_return_its_id() -> TestResult {
        let (_state, jobs, context) = jobs_context()?;
        let forget = forget_fact(&context, &["kurz".to_owned()]).map_err(ctx("forget"))?;
        let consolidate = consolidate_dispatch(&context, &[]).map_err(ctx("consolidate"))?;
        for out in [&forget, &consolidate] {
            let record = jobs.get(&job_id(out)?).map_err(ctx("get"))?;
            assert_eq!(record.job.state, JobState::Ready);
            assert_eq!(
                record.job.kind,
                JobKind::Custom("memory_maintenance".to_owned())
            );
        }
        // Standardfrist 30 s, keine Frist aus Konfiguration nötig.
        let data = consolidate.data.ok_or(TestError::Missing("data"))?;
        assert_eq!(data["deadline_secs"], 30);
        Ok(())
    }

    #[test]
    fn forget_without_job_store_is_not_available() -> TestResult {
        let context = crate::knowledge_test_support::op_context(ServiceMap::new())?;
        let result = forget_fact(&context, &["kurz".to_owned()]);
        assert!(
            matches!(result, Err(OpError::NotAvailable(_))),
            "{result:?}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod project_scope_tests {
    use super::*;
    use crate::project_memory::fixture::{IsolatedProject, Reads};
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::testutil::toks;
    use harw_memory::OriginLabel;
    use harw_operations::context::ServiceMap;
    use harw_session_store::JobStore;

    fn run(op: &OpContext, tokens: &[&str]) -> Result<OpOutput, OpError> {
        let tokens = toks(tokens);
        dispatch(
            op,
            &MemoryArgs {
                sub: tokens.first().cloned(),
                tail: tokens.into_iter().skip(1).collect(),
            },
        )
    }

    fn write(root: &Path, scope: FactScope, name: &str, origin: Option<OriginLabel>) -> TestResult {
        let mut store = FactStore::open(root, scope).map_err(ctx("open fact store"))?;
        if let Some(origin) = origin {
            store = store.with_origin(origin);
        }
        let now = time::OffsetDateTime::now_utc();
        store
            .write(&Fact {
                name: name.to_owned(),
                description: format!("Gartenregel {name}"),
                fact_type: FactType::Fact,
                scope,
                created: now,
                updated: now,
                confidence: 1.0,
                sources: Vec::new(),
                tags: Vec::new(),
                body: "Gartenregel".to_owned(),
            })
            .map_err(ctx("write fact"))
    }

    /// Gemeinsames Gedächtnis mit je einem Eintrag jeder Herkunft.
    fn seed_shared(project: &IsolatedProject) -> TestResult {
        let root = project.profile_dir().join("memories");
        write(
            &root,
            FactScope::Global,
            "allgemein",
            Some(OriginLabel::General),
        )?;
        let other = harw_memory::ProjectId::parse(&"c".repeat(32)).map_err(ctx("other id"))?;
        write(
            &root,
            FactScope::Global,
            "fremdprojekt",
            Some(OriginLabel::Project(other)),
        )?;
        write(&root, FactScope::Global, "unbelegt", None)
    }

    #[test]
    fn an_isolated_project_records_only_into_its_part() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let op = project.op_context()?;
        let recorded = run(&op, &["record", "Gartenregel", "eins"]).map_err(ctx("record fact"))?;
        let part = project.part()?;
        assert!(!recorded.text.contains(part.as_str()), "{}", recorded.text);

        let store =
            FactStore::open_existing(project.layout()?.root.join("memories"), FactScope::Project)
                .map_err(ctx("open part facts"))?;
        let facts = store.list().map_err(ctx("list part facts"))?;
        assert_eq!(facts.len(), 1);
        let label = OriginLabel::Project(project.project()?).as_source();
        assert_eq!(facts[0].sources, [label]);
        assert!(!project.folder.join(".harw/memories").exists());
        assert!(!project.profile_dir().join("memories").exists());

        let recalled = run(&op, &["recall", "Gartenregel"]).map_err(ctx("recall"))?;
        assert!(recalled.text.starts_with("1 Treffer"), "{}", recalled.text);
        Ok(())
    }

    #[test]
    fn the_tier_of_an_isolated_project_lies_in_its_part() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let op = project.op_context()?;
        for sub in ["list", "stats", "maintain"] {
            run(&op, &[sub]).map_err(ctx("tier subcommand"))?;
        }
        assert!(project.layout()?.tier.is_dir());
        Ok(())
    }

    #[test]
    fn global_effects_of_an_isolated_project_are_refused_and_write_nothing() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let op = project.op_context()?;
        for tokens in [
            &["record", "Gartenregel", "--global"][..],
            &["promote", "--to-global", "gartenregel"],
            &["promote", "gartenregel", "--global"],
            &["consolidate", "--global"],
        ] {
            let result = run(&op, tokens);
            assert!(
                matches!(result, Err(OpError::InvalidArguments(_))),
                "{tokens:?}: {result:?}"
            );
        }
        assert!(!project.profile_dir().join("memories").exists());
        assert!(!project.layout()?.root.join("memories").exists());
        Ok(())
    }

    #[test]
    fn recall_shows_shared_facts_only_as_far_as_they_are_granted() -> TestResult {
        let cases: [(Reads, &[&str]); 4] = [
            (Reads::default(), &[]),
            (
                Reads {
                    general: true,
                    ..Reads::default()
                },
                &["allgemein"],
            ),
            (
                Reads {
                    general: true,
                    unknown: true,
                    projects: false,
                },
                &["allgemein", "unbelegt"],
            ),
            (
                Reads {
                    projects: true,
                    ..Reads::default()
                },
                &["fremdprojekt"],
            ),
        ];
        for (reads, visible) in cases {
            let project = IsolatedProject::new(reads)?;
            seed_shared(&project)?;
            let op = project.op_context()?;
            let text = run(&op, &["recall", "Gartenregel"])
                .map_err(ctx("recall"))?
                .text;
            for name in ["allgemein", "fremdprojekt", "unbelegt"] {
                assert_eq!(text.contains(name), visible.contains(&name), "{text}");
            }
            let count = if visible.is_empty() {
                "Keine Treffer".to_owned()
            } else {
                format!("{} Treffer", visible.len())
            };
            assert!(text.starts_with(&count), "{text}");
        }
        Ok(())
    }

    #[test]
    fn recall_reads_trusted_projects_only_with_the_grant() -> TestResult {
        for granted in [false, true] {
            let project = IsolatedProject::new(Reads {
                projects: granted,
                ..Reads::default()
            })?;
            let other = project
                .folder
                .parent()
                .ok_or(TestError::Missing("work folder"))?
                .join("meadow");
            write(
                &other.join(".harw/memories"),
                FactScope::Project,
                "wiese",
                None,
            )?;
            harw_home::trust_project(&project.home, &other).map_err(ctx("trust project"))?;
            let op = project.op_context()?;
            let text = run(&op, &["recall", "Gartenregel"])
                .map_err(ctx("recall"))?
                .text;
            assert_eq!(text.contains("Projekt meadow"), granted, "{text}");
        }
        Ok(())
    }

    /// Zählt bei jeder Zulassung, wie viele Leser die Quelle schon hatte.
    struct CountingDelivery {
        parts: ProjectPartStore,
        allow: bool,
        readers_seen: std::sync::Mutex<Vec<usize>>,
    }

    impl ReleasedDelivery for CountingDelivery {
        fn admit(&self, _session: &str, source: &harw_home::ReleasedSource) -> Result<(), String> {
            let part = PartId::parse(source.part.as_str()).map_err(|error| error.to_string())?;
            let record = self.parts.load(&part).map_err(|error| error.to_string())?;
            self.readers_seen
                .lock()
                .map_err(|error| error.to_string())?
                .push(record.map_or(0, |record| record.readers().len()));
            if self.allow {
                Ok(())
            } else {
                Err("not recorded".to_owned())
            }
        }
    }

    #[test]
    fn recall_reads_a_released_project_only_with_the_delivery_service() -> TestResult {
        use harw_home::project_registry::{
            PolicyChange, register_ordinary, select_source, update_policy,
        };

        // Kein Dienst, ein ablehnender und ein zulassender.
        for allow in [None, Some(false), Some(true)] {
            let source = IsolatedProject::new(Reads::default())?;
            let principal =
                harw_home::UiaPrincipal::profile_root("default").map_err(ctx("principal"))?;
            let change = PolicyChange {
                released: Some(true),
                ..PolicyChange::default()
            };
            update_policy(
                &source.home,
                &source.record.id,
                &principal,
                source.record.revision,
                change,
            )
            .map_err(ctx("release"))?;
            let part = source.part()?;
            source
                .parts()
                .create(&part, &source.project()?)
                .map_err(ctx("create part"))?;
            let memories = source.layout()?.root.join("memories");
            write(&memories, FactScope::Project, "beet", None)?;

            let folder = source
                .folder
                .parent()
                .ok_or(TestError::Missing("work folder"))?
                .join("shop");
            fs::create_dir_all(&folder).map_err(ctx("create shop"))?;
            let shop = register_ordinary(&source.home, &folder, "shop").map_err(ctx("register"))?;
            select_source(
                &source.home,
                &shop.id,
                &principal,
                shop.revision,
                &source.record.id,
            )
            .map_err(ctx("select source"))?;
            let project = harw_home::ProjectRoot {
                trust_key: folder.clone(),
                root: folder,
                kind: harw_home::ProjectKind::Directory,
            };
            let context =
                harw_home::ResolvedHomeContext::new(&source.home, "default".to_owned(), project)
                    .map_err(ctx("bind ordinary project"))?;

            let mut services = ServiceMap::new();
            services.insert(Arc::new(context));
            let delivery = allow.map(|allow| {
                Arc::new(CountingDelivery {
                    parts: source.parts(),
                    allow,
                    readers_seen: std::sync::Mutex::new(Vec::new()),
                })
            });
            if let Some(delivery) = &delivery {
                let service: Arc<dyn ReleasedDelivery> = delivery.clone();
                services.insert(service);
            }
            let op = crate::knowledge_test_support::op_context(services)?;
            let text = run(&op, &["recall", "Gartenregel"])
                .map_err(ctx("recall"))?
                .text;

            assert!(!text.contains(part.as_str()), "{text}");
            assert_eq!(text.contains("beet"), allow == Some(true), "{text}");
            let expected = match allow {
                None => "sind hier nicht enthalten",
                Some(false) => "nicht verfügbare freigegebene Projektquellen: 1.",
                Some(true) => "[freigegebenes Projekt] beet",
            };
            assert!(text.contains(expected), "{text}");
            if let Some(delivery) = &delivery {
                let seen = delivery
                    .readers_seen
                    .lock()
                    .map_err(ctx("readers seen"))?
                    .clone();
                assert_eq!(seen, [0], "admitted before the reader is recorded");
            }
            let readers = source
                .parts()
                .load(&part)
                .map_err(ctx("load part"))?
                .map_or(0, |record| record.readers().len());
            assert_eq!(readers, usize::from(allow == Some(true)));
        }
        Ok(())
    }

    #[test]
    fn memory_jobs_of_an_isolated_project_need_its_own_ledger() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let shared = Arc::new(JobStore::new(&project.profile_dir()));
        let mut services = project.services();
        services.insert(Arc::clone(&shared));
        let op = crate::knowledge_test_support::op_context(services)?;
        for tokens in [&["forget", "eins"][..], &["consolidate"]] {
            let result = run(&op, tokens);
            assert!(
                matches!(result, Err(OpError::NotAvailable(_))),
                "{tokens:?}: {result:?}"
            );
        }
        assert!(!shared.root().exists(), "no job was admitted");

        let mut services = project.services();
        services.insert(Arc::new(JobStore::new(&project.layout()?.root)));
        let op = crate::knowledge_test_support::op_context(services)?;
        let own = project.layout()?.root.join("memories");
        for spec in [
            forget_spec(&op, "eins").map_err(ctx("forget spec"))?,
            consolidate_spec(&op, FactScope::Project).map_err(ctx("consolidate spec"))?,
        ] {
            assert_eq!(spec.project_root.as_ref(), Some(&own));
            assert_eq!(spec.global_root, None);
        }
        run(&op, &["forget", "eins"]).map_err(ctx("forget with own ledger"))?;
        Ok(())
    }

    #[test]
    fn a_changed_context_is_refused_before_anything_is_written() -> TestResult {
        let project = IsolatedProject::new(Reads {
            general: true,
            ..Reads::default()
        })?;
        let op = project.op_context()?;
        project.withdraw_general()?;
        for tokens in [
            &["record", "Gartenregel"][..],
            &["recall", "Gartenregel"],
            &["list"],
            &["maintain"],
        ] {
            let result = run(&op, tokens);
            assert!(
                matches!(result, Err(OpError::NotAvailable(_))),
                "{tokens:?}: {result:?}"
            );
        }
        assert!(!project.layout()?.root.join("memories").exists());
        Ok(())
    }

    #[test]
    fn an_ordinary_project_keeps_its_folder_and_gets_no_label() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let context = crate::config_util::test_home_context(home.path())?;
        let mut services = ServiceMap::new();
        services.insert(Arc::clone(&context));
        let op = crate::knowledge_test_support::op_context(services)?;
        let recorded = run(&op, &["record", "Gartenregel", "eins"]).map_err(ctx("record fact"))?;
        let root = context.project.root.join(".harw/memories");
        assert_eq!(context.project_home.memories_dir(), root);
        assert!(recorded.text.contains(&root.display().to_string()));
        let facts = FactStore::open_existing(&root, FactScope::Project)
            .and_then(|store| store.list())
            .map_err(ctx("list project facts"))?;
        assert_eq!(facts.len(), 1);
        assert!(facts[0].sources.is_empty());
        Ok(())
    }

    #[test]
    fn a_marked_folder_without_a_bound_home_is_refused() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let nested = project.folder.join("beds");
        for (root, cwd) in [(&project.folder, &project.folder), (&nested, &nested)] {
            assert!(matches!(
                refuse_marked_folder(root, cwd),
                Err(OpError::NotAvailable(_))
            ));
        }
        refuse_marked_folder(&project.home, &project.home).map_err(ctx("unmarked folder"))
    }

    #[test]
    fn topics_of_an_isolated_project_follow_the_grant() -> TestResult {
        use harw_knowledge::KnowledgeOrigin;

        let project = IsolatedProject::new(Reads {
            general: true,
            ..Reads::default()
        })?;
        let profile = KnowledgeStore::new(&harw_home::knowledge_dir(&project.profile_dir()));
        let mut services = project.services();
        services.insert(Arc::new(profile.clone()));
        let op = crate::knowledge_test_support::op_context(services)?;
        let caller = KnowledgeCaller::from_context(&op);
        let now = jiff::Timestamp::UNIX_EPOCH;
        for (store, name) in [
            (
                profile.clone().with_write_origin(KnowledgeOrigin::General),
                "allgemein",
            ),
            (profile, "unbelegt"),
        ] {
            let time = time::OffsetDateTime::UNIX_EPOCH;
            let fact = Fact {
                name: name.to_owned(),
                description: name.to_owned(),
                fact_type: FactType::Fact,
                scope: FactScope::Global,
                created: time,
                updated: time,
                confidence: 1.0,
                sources: Vec::new(),
                tags: Vec::new(),
                body: "Gartenregel".to_owned(),
            };
            promote_fact(&store, &caller, &fact, None, now).map_err(ctx("seed topic"))?;
        }
        run(&op, &["record", "eigen"]).map_err(ctx("record own fact"))?;
        run(&op, &["promote", "eigen"]).map_err(ctx("promote own fact"))?;

        let listed = run(&op, &["topics"]).map_err(ctx("topics"))?;
        let data = listed.data.ok_or(TestError::Missing("topics data"))?;
        let topics = data["topics"]
            .as_array()
            .ok_or(TestError::Missing("topics"))?;
        assert_eq!(topics.len(), 2, "{}", listed.text);
        assert_eq!(topics[0]["slug"], "eigen");
        assert!(topics[0].get("shared").is_none());
        assert_eq!(topics[1]["slug"], "allgemein");
        assert_eq!(topics[1]["shared"], true);
        assert!(!listed.text.contains("unbelegt"), "{}", listed.text);
        Ok(())
    }
}
