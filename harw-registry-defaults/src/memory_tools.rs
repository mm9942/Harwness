//! `MemoryToolProvider` — die Fakt-Werkzeuge `memory.recall` und
//! `memory.record` (Global-Memory Punkt 4): der Agent liest und schreibt
//! Fakten mitten in der Sitzung, scope-bewusst (`project` | `global`).
//!
//! # Verantwortung
//! Beide Werkzeuge arbeiten direkt auf [`harw_memory::FactStore`] — derselbe
//! Speicher wie `/memory record|recall` in `harw-ops`, aber ohne Umweg über
//! die Operations-Schicht. Die Wurzeln werden bei der Montage gebunden und
//! nie aus Argumenten gelesen:
//! - `project`: `<projekt>/.harw/memories/`,
//! - `global`: `<root-space>/profiles/<profil>/memories/` oder `None`, wenn an
//!   die Sitzung kein Root-Space gebunden ist (dann schlägt jeder globale
//!   Zugriff geschlossen fehl, kein Rückfall auf `~/.harw`).
//!
//! - `memory.recall {query, scope?, limit?}` — Stichwortsuche
//!   (`FactStore::search`), Projekt zuerst; je Treffer Scope, Name,
//!   Beschreibung, Typ, Vertrauen und gekürzter Body. Nur lesend.
//! - `memory.record {text, scope?, title?, type?}` — legt einen Fakt an (oder
//!   aktualisiert den inhaltsgleichen). Vorgabe-Scope `project`.
//!
//! # Projektgedächtnis (Plan 24)
//! [`ToolMemory`] trägt den aufgelösten [`ProjectMemoryContext`] in alle
//! Gedächtniswerkzeuge ([`MemoryToolProvider::with_project_memory`] und die
//! gleichnamigen Methoden der übrigen Provider). Ohne ihn gilt das Verhalten
//! oben. Mit ihm gilt für ein isoliertes Projekt:
//! - `memory.record` schreibt nur in den Anteil; `scope = "global"` wird
//!   abgelehnt.
//! - `memory.recall` liest den Anteil und nur die freigegebenen fremden
//!   Quellen. Fremde Treffer stehen getrennt unter `foreign`, sind mit ihrer
//!   Quelle markiert und je Turn über alle Werkzeuge hinweg auf
//!   [`MAX_FOREIGN_HITS`] Treffer und [`MAX_FOREIGN_TOKENS`] Token begrenzt.
//!
//! Liest eine Sitzung aus dem freigegebenen Anteil eines anderen Projekts, wird
//! sie dort vorher als Leserin verzeichnet; ab dann schreibt `memory.record`
//! einer gewöhnlichen Sitzung in den Leserbereich dieses Anteils.
//!
//! # Rechteklasse
//! - `memory.recall`: [`Permission::ReadWorkspace`], parallelsicher. Der
//!   Leservermerk ändert nur harness-eigenen Zustand, nie den Workspace.
//! - `memory.record`: [`Permission::WriteWorkspace`] — schreibend, damit für
//!   read-only Rollen nicht gewährbar. Das Werkzeug steht bewusst **nicht** in
//!   `AUTO_APPROVED_TOOLS`: die Standardpolitik fragt (fail-closed) bei jedem
//!   Aufruf, insbesondere für `scope = "global"`, das projektübergreifend
//!   wirkt. Auch `memory.recall` wird nicht auto-freigegeben (wie Kanban).
//!
//! # Redaction
//! `FactStore::write` schwärzt Body, Beschreibung und Tags. Weil Name und
//! Beschreibung hier aus dem Eingabetext abgeleitet werden, läuft
//! [`harw_memory::redact`] **vor** der Ableitung — ein Geheimnis landet so
//! weder im Dateinamen noch im Index. Ausgaben von `memory.recall` werden
//! defensiv ein zweites Mal geschwärzt (handbearbeitete Dateien).
//!
//! # Deckel
//! `limit` höchstens [`MAX_LIMIT`], Body je Treffer [`BODY_CHARS`] Zeichen,
//! Gesamttext [`MAX_OUTPUT_CHARS`]; Eingabetext höchstens [`MAX_TEXT_CHARS`].
//!
//! # Fehler
//! Kein Aufruf gibt `Err` zurück: ungültige Argumente und Speicherfehler
//! werden als [`ToolOutput::error`] gemeldet.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use harw_extension_api::{
    ToolCall, ToolExecutionContext, ToolExecutor, ToolExecutorFuture, ToolName, ToolOutput,
    ToolSpec,
};
use harw_home::{
    ProjectMemoryContext, ProjectMemoryState, ReleasedSource, project_dir_name, project_parts_dir,
    trusted_ordinary_roots,
};
use harw_knowledge::{KnowledgeOrigin, KnowledgeStore, OriginFilter, OriginProjects};
use harw_memory::{
    Fact, FactScope, FactStore, FactType, MemoryError, Origin, OriginLabel, PartId, PartState,
    ProjectId, ProjectPartStore, redact, slugify,
};
use harw_tools::args::parse_args;
use harw_tools::schema_helpers::{property, strict_object_schema};
use harw_tools::{FunctionToolSpec, JsonSchema, JsonSchemaType, Permission};
use serde::Deserialize;
use serde_json::Value;

/// Name des Lese-Werkzeugs.
pub const MEMORY_RECALL: &str = "memory.recall";

/// Name des Schreib-Werkzeugs.
pub const MEMORY_RECORD: &str = "memory.record";

/// Vorgabe für `limit`.
const DEFAULT_LIMIT: usize = 5;

/// Obergrenze für `limit`.
pub const MAX_LIMIT: usize = 20;

/// Länge eines Treffer-Bodys (Unicode-Zeichen).
pub const BODY_CHARS: usize = 1_500;

/// Gesamtdeckel der gelieferten Body-Texte je Aufruf (Unicode-Zeichen).
pub const MAX_OUTPUT_CHARS: usize = 12_000;

/// Obergrenze der Suchanfrage (Unicode-Zeichen).
const MAX_QUERY_CHARS: usize = 500;

/// Höchstzahl ausgewerteter Suchwörter.
const MAX_KEYWORDS: usize = 16;

/// Obergrenze des aufzuzeichnenden Textes (Unicode-Zeichen).
pub const MAX_TEXT_CHARS: usize = 4_000;

/// Länge der Beschreibung (Index-Zeile) in Unicode-Zeichen.
const DESCRIPTION_MAX_CHARS: usize = 120;

/// Versuche, einen freien Fakt-Namen zu finden.
const MAX_SLUG_ATTEMPTS: u32 = 50;

/// Höchstzahl fremder Treffer je Turn, über alle Gedächtniswerkzeuge hinweg.
pub const MAX_FOREIGN_HITS: usize = 8;

/// Höchstmenge fremder Treffer je Turn in Token, geschätzt als serialisierte
/// Bytes durch vier (wie in `harw-memory`).
pub const MAX_FOREIGN_TOKENS: usize = 1_024;

/// [`MAX_FOREIGN_TOKENS`] in Bytes.
const MAX_FOREIGN_BYTES: usize = MAX_FOREIGN_TOKENS * 4;

/// Verzeichnis der Fakten in einem Projektordner, Anteil oder Leserbereich.
const MEMORIES_DIR: &str = "memories";

/// Eine Quelle ließ sich nicht lesen; ohne Pfad und Ursache.
const UNREADABLE: &str = "die Quelle ist nicht lesbar";

/// Die Fakt-Werkzeuge über den bei der Montage gebundenen Wurzeln.
#[derive(Debug, Clone)]
pub struct MemoryToolProvider {
    roots: Arc<MemoryRoots>,
    memory: Option<ToolMemory>,
}

/// Die gebundenen Speicherwurzeln (`.../memories`).
#[derive(Debug, Clone)]
struct MemoryRoots {
    project: PathBuf,
    global: Option<PathBuf>,
}

impl MemoryToolProvider {
    /// Baut den Provider.
    ///
    /// # Argumente
    /// - `project` (`PathBuf`): `<projekt>/.harw/memories`.
    /// - `global` (`Option<PathBuf>`): `<root-space>/profiles/<profil>/memories`
    ///   oder `None`, wenn kein Root-Space gebunden ist.
    #[must_use]
    pub fn new(project: PathBuf, global: Option<PathBuf>) -> Self {
        Self {
            roots: Arc::new(MemoryRoots { project, global }),
            memory: None,
        }
    }

    /// Bindet das aufgelöste Projektgedächtnis der Sitzung; `None` ändert
    /// nichts.
    #[must_use]
    pub fn with_project_memory(mut self, memory: Option<ToolMemory>) -> Self {
        self.memory = memory;
        self
    }
}

// `memory.recall` liest nur (parallelsicher); `memory.record` schreibt.
harw_tools::tool_provider! {
    impl for MemoryToolProvider as provider, parallel_safe: [MEMORY_RECALL] {
        MEMORY_RECALL => {
            spec: recall_spec(),
            permission: Permission::ReadWorkspace,
            executor: MemoryExecutor {
                roots: Arc::clone(&provider.roots),
                memory: provider.memory.clone(),
                tool: MemoryTool::Recall,
            },
        },
        MEMORY_RECORD => {
            spec: record_spec(),
            permission: Permission::WriteWorkspace,
            executor: MemoryExecutor {
                roots: Arc::clone(&provider.roots),
                memory: provider.memory.clone(),
                tool: MemoryTool::Record,
            },
        },
    }
}

fn enum_property(description: &str, values: &[&str]) -> JsonSchema {
    let mut schema = property(JsonSchemaType::String, description);
    schema.enum_values = Some(
        values
            .iter()
            .map(|value| serde_json::json!(value))
            .collect(),
    );
    schema
}

fn recall_spec() -> ToolSpec {
    let mut props = BTreeMap::new();
    props.insert(
        "query".to_owned(),
        property(JsonSchemaType::String, "Stichwörter für die Suche."),
    );
    props.insert(
        "scope".to_owned(),
        enum_property(
            "Wo gesucht wird: project, global oder all (Vorgabe all, Projekt zuerst).",
            &["project", "global", "all"],
        ),
    );
    props.insert(
        "limit".to_owned(),
        property(
            JsonSchemaType::Integer,
            "Höchstzahl Treffer (1–20, Vorgabe 5).",
        ),
    );
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(MEMORY_RECALL),
        description: format!(
            "Ruft gespeicherte Fakten (Präferenzen, Entscheidungen, Fallen, Verweise) per \
             Stichwortsuche aus dem Projekt- und/oder dem globalen Gedächtnis ab. Liefert je \
             Treffer Scope, Name, Beschreibung, Typ und Inhalt (auf {BODY_CHARS} Zeichen \
             gekürzt). Höchstens {MAX_LIMIT} Treffer. Nur lesend."
        ),
        parameters: strict_object_schema(props, &["query"]),
        strict: true,
    })
}

fn record_spec() -> ToolSpec {
    let mut props = BTreeMap::new();
    props.insert(
        "text".to_owned(),
        property(
            JsonSchemaType::String,
            "Der festzuhaltende Fakt als Freitext. Keine Geheimnisse; sie werden geschwärzt.",
        ),
    );
    props.insert(
        "scope".to_owned(),
        enum_property(
            "project (Vorgabe, bleibt im Repo) oder global (projektübergreifend, braucht \
             Freigabe).",
            &["project", "global"],
        ),
    );
    props.insert(
        "title".to_owned(),
        property(
            JsonSchemaType::String,
            "Kurztitel; bestimmt Namen und Beschreibung. Ohne Angabe aus dem Text abgeleitet.",
        ),
    );
    props.insert(
        "type".to_owned(),
        enum_property(
            "Art des Fakts (Vorgabe fact).",
            &["fact", "decision", "preference", "pitfall", "reference"],
        ),
    );
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(MEMORY_RECORD),
        description: format!(
            "Hält einen Fakt im Gedächtnis fest (Projekt oder global); derselbe Text \
             aktualisiert den vorhandenen Fakt. Text höchstens {MAX_TEXT_CHARS} Zeichen; \
             Geheimnisse werden vor dem Speichern geschwärzt. Schreibend, erfordert Freigabe."
        ),
        parameters: strict_object_schema(props, &["text"]),
        strict: true,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemoryTool {
    Recall,
    Record,
}

struct MemoryExecutor {
    roots: Arc<MemoryRoots>,
    memory: Option<ToolMemory>,
    tool: MemoryTool,
}

impl ToolExecutor for MemoryExecutor {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        let arguments = call.arguments.clone();
        let session = context.session_id().to_string();
        let turn = context.turn_id().to_string();
        Box::pin(async move {
            let Some(memory) = &self.memory else {
                return Ok(match self.tool {
                    MemoryTool::Recall => execute_recall(&self.roots, arguments),
                    MemoryTool::Record => execute_record(&self.roots, arguments, &session),
                });
            };
            let call = memory.call(&session, &turn);
            Ok(memory.hide_part_paths(match self.tool {
                MemoryTool::Recall => recall_in_context(call, &self.roots, arguments),
                MemoryTool::Record => record_in_context(call, &self.roots, arguments),
            }))
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecallArgs {
    query: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordArgs {
    text: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default, rename = "type")]
    fact_type: Option<String>,
}

/// Kürzt `text` auf höchstens `max` Unicode-Zeichen (mit `…`).
fn clamp_chars(text: &str, max: usize) -> (String, bool) {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(max) {
        None => (trimmed.to_owned(), false),
        Some((cut, _)) => (format!("{}…", &trimmed[..cut]), true),
    }
}

/// `Ok(None)` steht für `all`/keine Angabe.
fn parse_scope(value: Option<&str>) -> Result<Option<FactScope>, String> {
    match value {
        None | Some("all") => Ok(None),
        Some("project") => Ok(Some(FactScope::Project)),
        Some("global") => Ok(Some(FactScope::Global)),
        Some(other) => Err(format!("unbekannter scope '{other}' (project|global|all)")),
    }
}

impl MemoryRoots {
    fn open(&self, scope: FactScope) -> Result<FactStore, String> {
        let root = match scope {
            FactScope::Project => Some(&self.project),
            FactScope::Global => self.global.as_ref(),
        }
        .ok_or_else(|| {
            "kein globaler Speicher: an die Sitzung ist kein Root-Space gebunden".to_owned()
        })?;
        FactStore::open(root, scope)
            .map_err(|error| format!("Fakt-Speicher ({scope}) öffnen fehlgeschlagen: {error}"))
    }
}

/// Eine geprüfte Anfrage von `memory.recall`.
struct RecallRequest {
    keywords: Vec<String>,
    limit: usize,
    /// `None` steht für alle Scopes.
    scope: Option<FactScope>,
}

impl RecallRequest {
    fn parse(arguments: &Value) -> Result<Self, ToolOutput> {
        let args: RecallArgs = parse_args(MEMORY_RECALL, arguments)?;
        let fail = |detail: String| Err(recall_error(&detail));
        let query = args.query.trim();
        if query.is_empty() {
            return fail("query ist leer".to_owned());
        }
        if query.chars().count() > MAX_QUERY_CHARS {
            return fail(format!("query länger als {MAX_QUERY_CHARS} Zeichen"));
        }
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT);
        if limit == 0 || limit > MAX_LIMIT {
            return fail(format!("limit muss zwischen 1 und {MAX_LIMIT} liegen"));
        }
        let scope = match parse_scope(args.scope.as_deref()) {
            Ok(scope) => scope,
            Err(error) => return fail(error),
        };
        Ok(Self {
            keywords: query
                .split_whitespace()
                .take(MAX_KEYWORDS)
                .map(str::to_owned)
                .collect(),
            limit,
            scope,
        })
    }

    fn keywords(&self) -> Vec<&str> {
        self.keywords.iter().map(String::as_str).collect()
    }
}

fn recall_error(detail: &str) -> ToolOutput {
    ToolOutput::error(format!("{MEMORY_RECALL}: {detail}"))
}

/// Kern von `memory.recall` (testbar ohne Sandbox-Kontext).
fn execute_recall(roots: &MemoryRoots, arguments: Value) -> ToolOutput {
    let request = match RecallRequest::parse(&arguments) {
        Ok(request) => request,
        Err(out) => return out,
    };
    match roots.recall(&request) {
        Ok(output) => ToolOutput::json(output),
        Err(error) => recall_error(&error),
    }
}

impl MemoryRoots {
    /// Sucht in den gebundenen Wurzeln, Projekt zuerst.
    fn recall(&self, request: &RecallRequest) -> Result<Value, String> {
        let scopes = match request.scope {
            Some(one) => vec![one],
            None => vec![FactScope::Project, FactScope::Global],
        };
        let keywords = request.keywords();
        let mut found: Vec<(FactScope, Fact)> = Vec::new();
        let mut global_unavailable = false;
        for scope in scopes {
            // Ohne Bindung wird Global bei `all` übersprungen, explizit nicht.
            if scope == FactScope::Global && request.scope.is_none() && self.global.is_none() {
                global_unavailable = true;
                continue;
            }
            let store = self.open(scope)?;
            let facts = store
                .search(&keywords, request.limit)
                .map_err(|error| format!("Suche ({scope}) fehlgeschlagen: {error}"))?;
            found.extend(facts.into_iter().map(|fact| (scope, fact)));
        }
        Ok(render_recall(found, request.limit, global_unavailable))
    }
}

/// Baut die Ausgabe der eigenen Treffer unter den Deckeln des Werkzeugs.
fn render_recall(
    mut found: Vec<(FactScope, Fact)>,
    limit: usize,
    global_unavailable: bool,
) -> Value {
    let mut truncated = found.len() > limit;
    found.truncate(limit);
    let mut budget = MAX_OUTPUT_CHARS;
    let mut hits = Vec::new();
    for (scope, fact) in &found {
        if budget == 0 {
            truncated = true;
            break;
        }
        let (body, body_truncated) = clamp_chars(&redact(&fact.body), BODY_CHARS.min(budget));
        budget = budget.saturating_sub(body.chars().count());
        truncated |= body_truncated;
        hits.push(fact_hit(*scope, fact, &body, body_truncated));
    }
    serde_json::json!({
        "hits": hits,
        "truncated": truncated,
        "global_unavailable": global_unavailable,
    })
}

/// Ein Treffer; `body` ist bereits geschwärzt und gekürzt.
fn fact_hit(scope: FactScope, fact: &Fact, body: &str, body_truncated: bool) -> Value {
    serde_json::json!({
        "scope": scope.as_str(),
        "name": fact.name,
        "description": redact(&fact.description),
        "type": fact.fact_type.as_str(),
        "confidence": fact.confidence,
        "tags": fact.tags.iter().map(|tag| redact(tag)).collect::<Vec<_>>(),
        "body": body,
        "body_truncated": body_truncated,
    })
}

/// `memory.recall` mit aufgelöstem Projektgedächtnis.
fn recall_in_context(call: MemoryCall<'_>, roots: &MemoryRoots, arguments: Value) -> ToolOutput {
    let request = match RecallRequest::parse(&arguments) {
        Ok(request) => request,
        Err(out) => return out,
    };
    match call.recall(roots, &request) {
        Ok(output) => ToolOutput::json(output),
        Err(error) => recall_error(&error),
    }
}

impl MemoryCall<'_> {
    fn recall(self, roots: &MemoryRoots, request: &RecallRequest) -> Result<Value, String> {
        let memory = self.memory;
        memory.check_read()?;
        let with_foreign = request.scope != Some(FactScope::Project);
        let mut output = match memory.context.part_layout() {
            None => roots.recall(request)?,
            Some(layout) => {
                let only_foreign = request.scope == Some(FactScope::Global);
                if only_foreign && !memory.has_foreign() {
                    return Err(
                        "dieses isolierte Projekt darf weder allgemeines Wissen noch Wissen \
                         anderer Projekte lesen"
                            .to_owned(),
                    );
                }
                let own = if only_foreign {
                    Vec::new()
                } else {
                    // Lesen legt nichts an: ein leerer Anteil bleibt leer.
                    existing_facts(
                        &layout.root.join(MEMORIES_DIR),
                        FactScope::Project,
                        &request.keywords(),
                        request.limit,
                    )
                    .map_err(|_| "der Fakt-Speicher des Projekts ist nicht lesbar".to_owned())?
                    .map_or_else(Vec::new, |(_, facts)| facts)
                };
                render_recall(
                    own.into_iter()
                        .map(|fact| (FactScope::Project, fact))
                        .collect(),
                    request.limit,
                    with_foreign && !memory.reads_foreign(),
                )
            }
        };
        if with_foreign {
            let mut foreign = self.foreign(request.limit);
            add_foreign_facts(
                memory,
                roots.global.as_deref(),
                &request.keywords(),
                &mut foreign,
            );
            foreign.attach(&mut output)?;
        }
        Ok(output)
    }
}

/// Sucht in einem Fakt-Speicher, ohne etwas anzulegen; `None`, wenn es ihn
/// nicht gibt.
fn existing_facts(
    dir: &Path,
    scope: FactScope,
    keywords: &[&str],
    limit: usize,
) -> Result<Option<(FactStore, Vec<Fact>)>, String> {
    let store = match FactStore::open_existing(dir, scope) {
        Ok(store) => store,
        Err(MemoryError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(_) => return Err(UNREADABLE.to_owned()),
    };
    let facts = store
        .search(keywords, limit)
        .map_err(|_| UNREADABLE.to_owned())?;
    Ok(Some((store, facts)))
}

/// Fügt die fremden Fakten hinzu: allgemeiner Speicher, Ordner gewöhnlicher
/// Projekte, freigegebene Anteile.
///
/// Die Bewertung von [`FactStore::search`] hängt nur vom einzelnen Fakt ab.
/// Alle Treffer zu suchen und danach nach Herkunft zu filtern ergibt darum
/// dieselbe Rangfolge, als wären die verborgenen Fakten nicht vorhanden.
fn add_foreign_facts(
    memory: &ToolMemory,
    global: Option<&Path>,
    keywords: &[&str],
    foreign: &mut ForeignHits<'_>,
) {
    const BODY: &str = "body";
    if memory.shared_filter().is_some() && foreign.turn_open() {
        let found = global
            .ok_or_else(|| UNREADABLE.to_owned())
            .and_then(|dir| shared_facts(memory, dir, keywords));
        foreign.take(BODY, found);
    }
    if memory.reads_project_folders() && foreign.turn_open() {
        match trusted_ordinary_roots(&memory.home) {
            Ok(folders) => {
                for folder in folders {
                    if !foreign.turn_open() {
                        break;
                    }
                    foreign.take(BODY, folder_facts(&folder, keywords));
                }
            }
            Err(_) => foreign.take(BODY, Err(UNREADABLE.to_owned())),
        }
    }
    foreign.add_released(BODY, |dir| {
        let found = existing_facts(
            &dir.join(MEMORIES_DIR),
            FactScope::Project,
            keywords,
            usize::MAX,
        )?;
        let mut hits = FoundHits::default();
        for fact in found.iter().flat_map(|(_, facts)| facts) {
            hits.push_fact(FactScope::Project, fact, |_| {});
        }
        Ok(hits)
    });
}

/// Fakten des allgemeinen Speichers, deren Herkunft erlaubt ist.
fn shared_facts(memory: &ToolMemory, dir: &Path, keywords: &[&str]) -> Result<FoundHits, String> {
    let mut hits = FoundHits::default();
    let Some((store, facts)) = existing_facts(dir, FactScope::Global, keywords, usize::MAX)? else {
        return Ok(hits);
    };
    for fact in &facts {
        let origin = store.origin_of(fact, |_| false);
        if !memory.allows_fact(&origin) {
            continue;
        }
        hits.push_fact(FactScope::Global, fact, |hit| match &origin {
            Origin::General => mark_source(hit, SOURCE_GENERAL, None),
            Origin::Project(id) => {
                mark_source(hit, SOURCE_PROJECT, id.as_ref().map(ProjectId::as_str));
            }
            Origin::Unknown => mark_source(hit, SOURCE_UNKNOWN, None),
        });
    }
    Ok(hits)
}

/// Fakten im Ordner eines vertrauten gewöhnlichen Projekts. Sie gelten wegen
/// ihres Ortes als Projektwissen; ein Link darf den Ort nicht umlenken.
fn folder_facts(folder: &Path, keywords: &[&str]) -> Result<FoundHits, String> {
    let mut hits = FoundHits::default();
    let dir = folder.join(project_dir_name()).join(MEMORIES_DIR);
    match std::fs::canonicalize(&dir) {
        Ok(real) if real == dir => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(hits),
        Ok(_) | Err(_) => return Err(UNREADABLE.to_owned()),
    }
    let name = folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let found = existing_facts(&dir, FactScope::Project, keywords, usize::MAX)?;
    for fact in found.iter().flat_map(|(_, facts)| facts) {
        hits.push_fact(FactScope::Project, fact, |hit| {
            mark_source(hit, SOURCE_PROJECT, None);
            if let (Some(hit), Some(name)) = (hit.as_object_mut(), &name) {
                hit.insert("folder".to_owned(), Value::from(name.as_str()));
            }
        });
    }
    Ok(hits)
}

/// Findet einen freien oder inhaltlich identischen Fakt-Namen ab `base`.
fn unique_slug(store: &FactStore, base: &str, body: &str) -> Result<String, String> {
    let mut candidate = base.to_owned();
    for suffix in 2..=MAX_SLUG_ATTEMPTS {
        match store
            .read(&candidate)
            .map_err(|error| format!("Fakt lesen fehlgeschlagen: {error}"))?
        {
            None => return Ok(candidate),
            // `FactStore::write` hängt einen abschließenden Zeilenumbruch an;
            // der Vergleich löst ihn, damit derselbe Text idempotent bleibt.
            Some(existing)
                if existing.body.trim_end_matches('\n') == body.trim_end_matches('\n') =>
            {
                return Ok(candidate);
            }
            Some(_) => candidate = format!("{base}-{suffix}"),
        }
    }
    Err(format!(
        "kein freier Fakt-Name für '{base}' gefunden ({MAX_SLUG_ATTEMPTS} Kollisionen)"
    ))
}

/// Kern von `memory.record` (testbar ohne Sandbox-Kontext). Die Freigabe für
/// den Aufruf holt die Standardpolitik vorher (nicht auto-freigegeben).
fn execute_record(roots: &MemoryRoots, arguments: Value, session: &str) -> ToolOutput {
    record_with(arguments, session, |scope| roots.open(scope))
}

/// `memory.record` mit aufgelöstem Projektgedächtnis.
fn record_in_context(call: MemoryCall<'_>, roots: &MemoryRoots, arguments: Value) -> ToolOutput {
    let memory = call.memory;
    record_with(arguments, call.session, |scope| {
        memory.check_write()?;
        let store = match memory.record_target(call.session, scope)? {
            RecordTarget::Ordinary => roots.open(scope)?,
            RecordTarget::Area(dir) => FactStore::open(dir, scope)
                .map_err(|_| "der Fakt-Speicher des Projekts lässt sich nicht öffnen".to_owned())?,
        };
        Ok(match memory.origin_label() {
            Some(label) => store.with_origin(label),
            None => store,
        })
    })
}

/// Prüft die Argumente, holt danach den Speicher über `open` und schreibt.
fn record_with(
    arguments: Value,
    session: &str,
    open: impl FnOnce(FactScope) -> Result<FactStore, String>,
) -> ToolOutput {
    let args: RecordArgs = match parse_args(MEMORY_RECORD, &arguments) {
        Ok(args) => args,
        Err(out) => return out,
    };
    let fail = |detail: String| ToolOutput::error(format!("{MEMORY_RECORD}: {detail}"));
    if args.text.chars().count() > MAX_TEXT_CHARS {
        return fail(format!("text länger als {MAX_TEXT_CHARS} Zeichen"));
    }
    // Redaction vor jeder Ableitung (Name, Beschreibung, Vergleich).
    let text = redact(args.text.trim());
    if text.trim().is_empty() {
        return fail("text ist leer".to_owned());
    }
    let scope = match parse_scope(args.scope.as_deref()) {
        Ok(Some(scope)) => scope,
        Ok(None) if args.scope.is_some() => {
            return fail("scope muss project oder global sein".to_owned());
        }
        Ok(None) => FactScope::Project,
        Err(error) => return fail(error),
    };
    let fact_type = match args.fact_type.as_deref() {
        None => FactType::Fact,
        Some(label) => match label.parse::<FactType>() {
            Ok(fact_type) => fact_type,
            Err(_) => return fail(format!("unbekannter type '{label}'")),
        },
    };
    let store = match open(scope) {
        Ok(store) => store,
        Err(error) => return fail(error),
    };
    let title = args
        .title
        .as_deref()
        .map(|title| redact(title.trim()))
        .filter(|title| !title.is_empty());
    let label = title.as_deref().unwrap_or(&text);
    let name = match unique_slug(&store, &slugify(label), &text) {
        Ok(name) => name,
        Err(error) => return fail(error),
    };
    let now = time::OffsetDateTime::now_utc();
    let fact = Fact {
        name: name.clone(),
        description: clamp_chars(label, DESCRIPTION_MAX_CHARS).0,
        fact_type,
        scope,
        created: now,
        updated: now,
        confidence: 1.0,
        sources: vec![format!("session:{session}")],
        tags: Vec::new(),
        body: text,
    };
    if let Err(error) = store.write(&fact) {
        return fail(format!("Fakt schreiben fehlgeschlagen: {error}"));
    }
    ToolOutput::json(serde_json::json!({
        "recorded": true,
        "name": name,
        "scope": scope.as_str(),
        "type": fact_type.as_str(),
    }))
}

// ---------------------------------------------------------------------
// Projektgedächtnis aller Gedächtniswerkzeuge
// ---------------------------------------------------------------------

const SOURCE_GENERAL: &str = "general";
const SOURCE_PROJECT: &str = "project";
const SOURCE_UNKNOWN: &str = "unknown";
const SOURCE_RELEASED: &str = "released_project";

/// Was die Laufzeit festhält, bevor eine Sitzung Inhalte aus einer
/// freigegebenen Quelle bekommt.
///
/// # Beschreibung
/// Der Aufruf kommt vor dem Leser-Eintrag im Anteil der Quelle und vor jedem
/// ausgelieferten Text. Die Implementierung merkt sich, ab welcher Stelle des
/// Gesprächs es fremdes Wissen enthält, damit der Verlauf nach dem Ende der
/// Freigabe ohne diesen Teil weitergeht.
pub trait ReleasedDelivery: Send + Sync {
    /// Lässt die Auslieferung aus `source` an `session` zu.
    ///
    /// # Errors
    /// Die Stelle ist nicht festgehalten; dann darf nichts aus der Quelle
    /// ausgeliefert werden. Der Text nennt weder Pfade noch Kennungen.
    fn admit(&self, session: &str, source: &ReleasedSource) -> Result<(), String>;
}

/// Das aufgelöste Projektgedächtnis einer Sitzung für die Werkzeuge.
///
/// # Beschreibung
/// Nur vertrauenswürdiger Laufzeitcode baut dieses Objekt; kein
/// Modell-Argument bestimmt Projekt, Anteil, Pfad oder Quelle. Je
/// Sitzungsmontage entsteht genau eines, das in alle Provider geklont wird:
/// die Klone teilen sich das Turn-Budget fremder Treffer.
///
/// Fehlertexte nennen nur den festen Grund des Zustands, nie Pfade oder
/// Kennungen.
#[derive(Clone)]
pub struct ToolMemory {
    context: Arc<ProjectMemoryContext>,
    home: PathBuf,
    parts: ProjectPartStore,
    shared_knowledge: Option<Arc<KnowledgeStore>>,
    /// Verbrauch des laufenden Turns je Sitzung.
    turns: Arc<Mutex<HashMap<String, TurnUse>>>,
    /// Vor jeder Auslieferung aus einer freigegebenen Quelle gefragt.
    delivery: Option<Arc<dyn ReleasedDelivery>>,
}

/// Was ein Turn an fremden Treffern bereits erhalten hat.
#[derive(Default)]
struct TurnUse {
    turn: String,
    hits: usize,
    bytes: usize,
}

/// Der Kontext enthält Pfade und Kennungen; gezeigt wird nur der Zustand.
impl fmt::Debug for ToolMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolMemory")
            .field("state", &self.context.state())
            .finish_non_exhaustive()
    }
}

/// Wohin `memory.record` schreibt.
enum RecordTarget {
    /// Die Wurzeln der Montage, wie ohne Projektgedächtnis.
    Ordinary,
    /// Der eigene Anteil oder ein Leserbereich.
    Area(PathBuf),
}

impl ToolMemory {
    /// Baut das Objekt aus dem Kontext der Sitzung.
    ///
    /// # Argumente
    /// - `context` ([`ProjectMemoryContext`]): von der Laufzeit aufgelöst.
    /// - `home` (`&Path`): der Root-Space.
    /// - `part_base` (`&Path`): das Verzeichnis der Anteile, mit dem `context`
    ///   aufgelöst wurde (Profil- oder Instanzverzeichnis).
    #[must_use]
    pub fn new(context: ProjectMemoryContext, home: &Path, part_base: &Path) -> Self {
        Self {
            context: Arc::new(context),
            home: home.to_path_buf(),
            parts: ProjectPartStore::new(project_parts_dir(part_base)),
            shared_knowledge: None,
            turns: Arc::default(),
            delivery: None,
        }
    }

    /// Fragt `delivery` vor jeder Auslieferung aus einer freigegebenen Quelle.
    /// Lehnt sie ab, zählt die Quelle als nicht verfügbar.
    #[must_use]
    pub fn with_released_delivery(mut self, delivery: Arc<dyn ReleasedDelivery>) -> Self {
        self.delivery = Some(delivery);
        self
    }

    /// Hängt den allgemeinen Wissensspeicher des Profils an. Er wird nur
    /// gelesen, und nur für ein isoliertes Projekt.
    #[must_use]
    pub fn with_shared_knowledge(mut self, store: Arc<KnowledgeStore>) -> Self {
        self.shared_knowledge = Some(store);
        self
    }

    /// Bindet Sitzung und Turn eines Werkzeugaufrufs.
    pub(crate) fn call<'a>(&'a self, session: &'a str, turn: &'a str) -> MemoryCall<'a> {
        MemoryCall {
            memory: self,
            session,
            turn,
        }
    }

    pub(crate) fn is_isolated(&self) -> bool {
        self.context.state() == ProjectMemoryState::Isolated
    }

    /// Die Skill-Ablage des isolierten Projekts, sonst `None`.
    pub(crate) fn part_skills(&self) -> Option<PathBuf> {
        self.context.part_layout().map(|layout| layout.skills)
    }

    /// Ob gelesen werden darf. Ein gewöhnliches Projekt ohne freigegebene
    /// Quellen braucht keine erneute Prüfung.
    pub(crate) fn check_read(&self) -> Result<(), String> {
        self.require_memory()?;
        if self.is_isolated() || !self.context.reads().sources.is_empty() {
            self.recheck()?;
        }
        Ok(())
    }

    /// Ob geschrieben werden darf; prüft immer den aktuellen Stand.
    pub(crate) fn check_write(&self) -> Result<(), String> {
        self.require_memory()?;
        self.recheck()
    }

    /// [`Self::check_read`] und die Zugehörigkeit von `store`.
    pub(crate) fn check_knowledge_read(&self, store: &KnowledgeStore) -> Result<(), String> {
        self.check_read()?;
        self.own_knowledge(store)
    }

    /// Workbench neural observation is limited to the exact original
    /// active isolated project's own knowledge store. No released/shared
    /// project read, Diary grant, or general profile is accepted here.
    pub(crate) fn native_workbench_origin(&self, store:&KnowledgeStore)
        ->Result<harw_knowledge::OriginProjectId,String> {
        self.check_knowledge_read(store)?;
        self.recheck()?;
        if !self.is_isolated() { return Err("WorkBench source is not isolated".into()); }
        self.require_active_part()?;
        let project=self.own_project()
            .and_then(|id|harw_knowledge::OriginProjectId::parse(id.as_str()))
            .ok_or_else(||"unknown WorkBench project origin".to_owned())?;
        if store.write_origin()!=&KnowledgeOrigin::Project(project.clone()) {
            return Err("unbound WorkBench origin".into());
        }
        Ok(project)
    }

    /// Native experience processing is restricted to the currently bound
    /// project's own explicitly labelled knowledge. Do not reuse the much
    /// broader shared/released project-read filter for this purpose.
    pub(crate) fn native_diary_filter(&self, store: &KnowledgeStore) -> Result<OriginFilter, String> {
        self.check_knowledge_read(store)?;
        self.recheck()?;
        self.require_active_part()?;
        if !self.is_isolated()
            && !self.shared_knowledge.as_ref().is_some_and(|shared| shared.root() == store.root())
        {
            return Err("unbound knowledge store".to_owned());
        }
        let project = self.own_project()
            .and_then(|id| harw_knowledge::OriginProjectId::parse(id.as_str()))
            .ok_or_else(|| "unknown project origin".to_owned())?;
        if store.write_origin() != &KnowledgeOrigin::Project(project.clone()) {
            return Err("unbound knowledge origin".to_owned());
        }
        Ok(OriginFilter {
            general: false,
            unknown: false,
            projects: OriginProjects::Only(std::iter::once(project).collect()),
        })
    }

    /// Ob diese Sitzung in ihren Wissensspeicher schreiben darf.
    pub(crate) fn check_knowledge_write(
        &self,
        store: &KnowledgeStore,
        session: &str,
    ) -> Result<(), String> {
        self.check_write()?;
        self.own_knowledge(store)?;
        self.refuse_after_released_read(session)?;
        self.require_active_part()
    }

    fn require_memory(&self) -> Result<(), String> {
        // Nicht `allows_turn()`: bei beschädigter Registry darf ein Turn
        // laufen, aber ohne Projektgedächtnis.
        if self.context.write_root().is_some() {
            return Ok(());
        }
        let refusal = "für diese Sitzung ist kein Projektgedächtnis verfügbar";
        Err(match self.context.state().reason() {
            Some(reason) => format!("{refusal}: {reason}"),
            None => refusal.to_owned(),
        })
    }

    fn recheck(&self) -> Result<(), String> {
        self.context.recheck().map_err(|_| {
            "die Rechte am Projektgedächtnis haben sich geändert oder sind nicht prüfbar; \
             die Sitzung muss neu geöffnet werden"
                .to_owned()
        })
    }

    /// Ein isoliertes Projekt benutzt nur den Wissensspeicher seines Anteils.
    fn own_knowledge(&self, store: &KnowledgeStore) -> Result<(), String> {
        match self.context.part_layout() {
            Some(layout) if layout.knowledge != store.root() => {
                Err("der Wissensspeicher gehört nicht zu diesem isolierten Projekt".to_owned())
            }
            _ => Ok(()),
        }
    }

    /// Ein isoliertes Projekt schreibt nur in einen aktiven Anteil. Er wird
    /// hier nie angelegt: das nähme einen gelöschten wieder in Betrieb.
    pub(crate) fn require_active_part(&self) -> Result<(), String> {
        if !self.is_isolated() {
            return Ok(());
        }
        let active = self
            .context
            .part()
            .and_then(|part| PartId::parse(part.as_str()).ok())
            .and_then(|part| self.parts.load(&part).ok().flatten())
            .is_some_and(|record| record.state() == PartState::Active);
        if active {
            Ok(())
        } else {
            Err("der Anteil des isolierten Projekts ist nicht aktiv".to_owned())
        }
    }

    /// Die freigegebenen Anteile, aus denen diese Sitzung schon gelesen hat.
    fn released_reads_of(&self, session: &str) -> Result<Vec<PartId>, String> {
        let records = self.parts.list().map_err(|_| {
            "es ist nicht prüfbar, ob diese Sitzung aus isolierten Projekten gelesen hat".to_owned()
        })?;
        Ok(records
            .iter()
            .filter(|record| {
                record
                    .readers()
                    .iter()
                    .any(|reader| reader.session() == session)
            })
            .map(|record| record.part().clone())
            .collect())
    }

    /// Lehnt Schreibvorgänge ab, deren Format die Sichtbarkeitsbedingung einer
    /// freigegebenen Quelle nicht tragen kann.
    pub(crate) fn refuse_after_released_read(&self, session: &str) -> Result<(), String> {
        if self.released_reads_of(session)?.is_empty() {
            Ok(())
        } else {
            Err(
                "diese Sitzung hat aus einem freigegebenen isolierten Projekt gelesen; das \
                 Ergebnis darf nicht hier gespeichert werden"
                    .to_owned(),
            )
        }
    }

    /// Herkunft neuer Einträge. Ohne Projektkennung bleiben sie unbekannt, nie
    /// „allgemein“.
    fn origin_label(&self) -> Option<OriginLabel> {
        self.own_project().map(OriginLabel::Project)
    }

    fn own_project(&self) -> Option<ProjectId> {
        self.context
            .project()
            .and_then(|id| ProjectId::parse(id.as_str()).ok())
    }

    /// Wohin `memory.record` in dieser Sitzung schreibt. Nach dem Lesen einer
    /// freigegebenen Quelle nie mehr in das normale Gedächtnis.
    fn record_target(&self, session: &str, scope: FactScope) -> Result<RecordTarget, String> {
        if let Some(layout) = self.context.part_layout() {
            if scope == FactScope::Global {
                return Err(
                    "ein isoliertes Projekt schreibt nicht in das globale Gedächtnis".to_owned(),
                );
            }
            self.refuse_after_released_read(session)?;
            self.require_active_part()?;
            return Ok(RecordTarget::Area(layout.root.join(MEMORIES_DIR)));
        }
        let read = self.released_reads_of(session)?;
        let part = match read.as_slice() {
            [] => return Ok(RecordTarget::Ordinary),
            [part] => part,
            _ => {
                return Err(
                    "diese Sitzung hat aus mehreren freigegebenen Projekten gelesen; dafür gibt \
                     es keinen gemeinsamen Speicherort"
                        .to_owned(),
                );
            }
        };
        if scope == FactScope::Global {
            return Err(
                "diese Sitzung hat aus einem freigegebenen isolierten Projekt gelesen und \
                 schreibt nicht mehr in das globale Gedächtnis"
                    .to_owned(),
            );
        }
        let selected = self
            .context
            .reads()
            .sources
            .iter()
            .any(|source| source.part.as_str() == part.as_str());
        let area = self
            .own_project()
            .filter(|_| selected)
            .and_then(|own| self.parts.reader_area(part, &own).ok())
            .ok_or_else(|| {
                "diese Sitzung hat aus einem isolierten Projekt gelesen, das nicht mehr \
                 freigegeben oder ausgewählt ist"
                    .to_owned()
            })?;
        Ok(RecordTarget::Area(area.join(MEMORIES_DIR)))
    }

    /// Was aus gemeinsamen Speichern sichtbar ist; `None` heißt: sie werden
    /// nicht geöffnet. Ein gewöhnliches Projekt liest sie wie bisher selbst.
    fn shared_filter(&self) -> Option<OriginFilter> {
        let reads = self.context.reads();
        (self.is_isolated() && (reads.general || reads.project_entries)).then(|| OriginFilter {
            general: reads.general,
            projects: if reads.project_entries {
                OriginProjects::Any
            } else {
                OriginProjects::None
            },
            unknown: reads.general && reads.include_unknown_origin,
        })
    }

    fn allows_fact(&self, origin: &Origin) -> bool {
        let reads = self.context.reads();
        match origin {
            Origin::General => reads.general,
            Origin::Project(_) => reads.project_entries,
            Origin::Unknown => reads.general && reads.include_unknown_origin,
        }
    }

    /// Ob Fakten aus den Ordnern gewöhnlicher Projekte dazugehören.
    fn reads_project_folders(&self) -> bool {
        self.is_isolated() && self.context.reads().project_entries
    }

    /// Ob überhaupt etwas Fremdes gelesen werden darf.
    fn reads_foreign(&self) -> bool {
        self.shared_filter().is_some() || !self.context.reads().sources.is_empty()
    }

    /// [`Self::reads_foreign`], oder eine ausgewählte Quelle ist nicht
    /// verfügbar und wird deshalb gemeldet.
    fn has_foreign(&self) -> bool {
        self.reads_foreign() || !self.context.unavailable_sources().is_empty()
    }

    /// Liest eine freigegebene Quelle und, falls dieses Projekt dort schon
    /// Leser ist, seinen Leserbereich. Beide haben das Layout eines Anteils.
    fn read_released(
        &self,
        source: &ReleasedSource,
        part: &PartId,
        read: &mut impl FnMut(&Path) -> Result<FoundHits, String>,
    ) -> Result<FoundHits, String> {
        let record = self
            .parts
            .load(part)
            .ok()
            .flatten()
            .filter(|record| {
                record.state() == PartState::Active
                    && record.project().as_str() == source.project.as_str()
                    && source.root == self.parts.part_dir(part)
            })
            .ok_or_else(|| UNREADABLE.to_owned())?;
        let mut found = read(&source.root)?;
        if !self.is_isolated()
            && let Some(own) = self.own_project()
            && record
                .readers()
                .iter()
                .any(|reader| *reader.project() == own)
        {
            let area = self
                .parts
                .reader_area(part, &own)
                .map_err(|_| UNREADABLE.to_owned())?;
            found.append(read(&area)?);
        }
        Ok(found)
    }

    /// Entfernt die Pfade von Anteilen aus einer Ausgabe; Speicherfehler nennen
    /// sonst ihren Ort samt Kennung.
    pub(crate) fn hide_part_paths(&self, mut output: ToolOutput) -> ToolOutput {
        let own = self.context.part_layout().map(|layout| layout.root);
        let roots: Vec<String> = own
            .iter()
            .chain(
                self.context
                    .reads()
                    .sources
                    .iter()
                    .map(|source| &source.root),
            )
            .map(|root| root.display().to_string())
            .collect();
        if roots.is_empty() {
            return output;
        }
        match &mut output {
            ToolOutput::Text { content: text } | ToolOutput::Error { message: text } => {
                hide_paths(text, &roots);
            }
            ToolOutput::Json { content } => hide_paths_in(content, &roots),
        }
        output
    }
}

fn hide_paths(text: &mut String, roots: &[String]) {
    for root in roots {
        if text.contains(root.as_str()) {
            *text = text.replace(root.as_str(), "<Projektanteil>");
        }
    }
}

fn hide_paths_in(value: &mut Value, roots: &[String]) {
    match value {
        Value::String(text) => hide_paths(text, roots),
        Value::Array(items) => items.iter_mut().for_each(|item| hide_paths_in(item, roots)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|field| hide_paths_in(field, roots)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Führt `run` nur aus, wenn `check` zustimmt. Ohne Projektgedächtnis gibt es
/// nichts zu prüfen.
pub(crate) fn guarded(
    memory: Option<&ToolMemory>,
    tool: &str,
    check: impl FnOnce(&ToolMemory) -> Result<(), String>,
    run: impl FnOnce() -> ToolOutput,
) -> ToolOutput {
    let Some(memory) = memory else {
        return run();
    };
    match check(memory) {
        Ok(()) => memory.hide_part_paths(run()),
        Err(error) => ToolOutput::error(format!("{tool}: {error}")),
    }
}

/// Ein Werkzeugaufruf mit Projektgedächtnis. Sitzung und Turn stammen aus dem
/// [`ToolExecutionContext`].
#[derive(Clone, Copy)]
pub(crate) struct MemoryCall<'a> {
    pub(crate) memory: &'a ToolMemory,
    session: &'a str,
    turn: &'a str,
}

impl<'a> MemoryCall<'a> {
    /// Beginnt die Sammlung fremder Treffer dieses Aufrufs, höchstens `limit`.
    pub(crate) fn foreign(self, limit: usize) -> ForeignHits<'a> {
        let mut turns = self
            .memory
            .turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let used = turns.entry(self.session.to_owned()).or_default();
        if used.turn != self.turn {
            *used = TurnUse {
                turn: self.turn.to_owned(),
                ..TurnUse::default()
            };
        }
        ForeignHits {
            memory: self.memory,
            session: self.session,
            turns,
            limit,
            hits: Vec::new(),
            truncated: false,
            full: false,
            released: false,
            unavailable: 0,
        }
    }
}

/// Treffer einer fremden Quelle, bereits nach Herkunft gefiltert und in
/// Rangfolge.
#[derive(Default)]
pub(crate) struct FoundHits {
    pub(crate) hits: Vec<Value>,
    /// Es gab weitere Treffer oder längere Texte.
    pub(crate) truncated: bool,
}

impl FoundHits {
    fn append(&mut self, other: Self) {
        self.hits.extend(other.hits);
        self.truncated |= other.truncated;
    }

    fn push_fact(&mut self, scope: FactScope, fact: &Fact, mark: impl FnOnce(&mut Value)) {
        let (body, body_truncated) = clamp_chars(&redact(&fact.body), BODY_CHARS);
        let mut hit = fact_hit(scope, fact, &body, body_truncated);
        mark(&mut hit);
        self.hits.push(hit);
        self.truncated |= body_truncated;
    }
}

fn mark_source(hit: &mut Value, source: &str, project: Option<&str>) {
    let Some(hit) = hit.as_object_mut() else {
        return;
    };
    hit.insert("source".to_owned(), Value::from(source));
    if let Some(project) = project {
        hit.insert("project".to_owned(), Value::from(project));
    }
}

/// Markiert einen Treffer aus dem allgemeinen Wissensspeicher.
pub(crate) fn mark_origin(hit: &mut Value, origin: &KnowledgeOrigin) {
    match origin {
        KnowledgeOrigin::General => mark_source(hit, SOURCE_GENERAL, None),
        KnowledgeOrigin::Project(id) => mark_source(hit, SOURCE_PROJECT, Some(id.as_str())),
        KnowledgeOrigin::Unknown => mark_source(hit, SOURCE_UNKNOWN, None),
    }
}

/// Die fremden Treffer eines Aufrufs unter dem gemeinsamen Turn-Budget.
///
/// Hält die Sperre des Budgets für den ganzen synchronen Aufruf, damit
/// parallele Aufrufe es nicht überziehen; darf deshalb nie über ein `await`
/// leben.
pub(crate) struct ForeignHits<'a> {
    memory: &'a ToolMemory,
    session: &'a str,
    turns: MutexGuard<'a, HashMap<String, TurnUse>>,
    limit: usize,
    hits: Vec<Value>,
    /// Die Schranke des Aufrufs oder eine Quelle ließ etwas weg.
    truncated: bool,
    /// Das Turn-Budget ließ etwas weg.
    full: bool,
    /// Es sind Treffer aus freigegebenen Anteilen dabei.
    released: bool,
    unavailable: usize,
}

impl ForeignHits<'_> {
    fn used(&mut self) -> &mut TurnUse {
        self.turns.entry(self.session.to_owned()).or_default()
    }

    /// Ob der Turn noch Treffer zulässt. Sonst wird keine Quelle mehr gelesen,
    /// und die Ausgabe nennt die Grenze.
    fn turn_open(&mut self) -> bool {
        let used = self.used();
        if used.hits >= MAX_FOREIGN_HITS || used.bytes >= MAX_FOREIGN_BYTES {
            self.full = true;
        }
        !self.full
    }

    /// Nimmt einen Treffer auf und kürzt dafür nötigenfalls den Text in
    /// `text_field`; `false`, wenn er nicht mehr passt.
    fn offer(&mut self, hit: Value, text_field: &str) -> bool {
        if self.hits.len() >= self.limit {
            self.truncated = true;
            return false;
        }
        let used = self.used();
        let room = MAX_FOREIGN_BYTES.saturating_sub(used.bytes);
        if used.hits >= MAX_FOREIGN_HITS {
            self.full = true;
            return false;
        }
        let hit = if hit.to_string().len() > room {
            self.full = true;
            match shorten_hit(hit, text_field, room) {
                Some(hit) => hit,
                None => return false,
            }
        } else {
            hit
        };
        let cost = hit.to_string().len();
        let used = self.used();
        used.hits += 1;
        used.bytes += cost;
        self.hits.push(hit);
        true
    }

    /// Bietet die Treffer einer gemeinsamen Quelle an; ein Lesefehler zählt als
    /// nicht verfügbar und lässt die eigenen Ergebnisse unberührt.
    fn take(&mut self, text_field: &str, found: Result<FoundHits, String>) {
        let Ok(found) = found else {
            self.unavailable += 1;
            return;
        };
        self.truncated |= found.truncated;
        for hit in found.hits {
            if !self.offer(hit, text_field) {
                break;
            }
        }
    }

    /// Liest den allgemeinen Wissensspeicher, falls das Projekt es darf. `read`
    /// muss den Filter vor Rangfolge und Zählung anwenden.
    pub(crate) fn add_shared(
        &mut self,
        text_field: &str,
        read: impl FnOnce(&KnowledgeStore, &OriginFilter) -> Result<FoundHits, String>,
    ) {
        let memory = self.memory;
        let Some(filter) = memory.shared_filter() else {
            return;
        };
        if !self.turn_open() {
            return;
        }
        let found = match memory.shared_knowledge.as_deref() {
            Some(store) => read(store, &filter),
            None => Err(UNREADABLE.to_owned()),
        };
        self.take(text_field, found);
    }

    /// Liest die freigegebenen Anteile; `read` bekommt ein Verzeichnis mit dem
    /// Layout eines Anteils.
    ///
    /// Erst lässt [`ReleasedDelivery`] die Auslieferung zu, dann wird die Sitzung
    /// in der Quelle dauerhaft als Leserin verzeichnet, bevor der erste Treffer
    /// aufgenommen wird. Scheitert eines davon, kommt nichts aus dieser Quelle.
    pub(crate) fn add_released(
        &mut self,
        text_field: &str,
        mut read: impl FnMut(&Path) -> Result<FoundHits, String>,
    ) {
        let memory = self.memory;
        for source in &memory.context.reads().sources {
            if !self.turn_open() {
                return;
            }
            let Ok(part) = PartId::parse(source.part.as_str()) else {
                self.unavailable += 1;
                continue;
            };
            let Ok(found) = memory.read_released(source, &part, &mut read) else {
                self.unavailable += 1;
                continue;
            };
            if found.hits.is_empty() {
                continue;
            }
            if self.hits.len() >= self.limit {
                self.truncated = true;
                return;
            }
            let admitted = memory
                .delivery
                .as_ref()
                .is_none_or(|delivery| delivery.admit(self.session, source).is_ok());
            if !admitted {
                self.unavailable += 1;
                continue;
            }
            let recorded = memory.own_project().is_some_and(|own| {
                memory
                    .parts
                    .record_reader(&part, self.session, &own)
                    .is_ok()
            });
            if !recorded {
                self.unavailable += 1;
                continue;
            }
            self.truncated |= found.truncated;
            for mut hit in found.hits {
                mark_source(&mut hit, SOURCE_RELEASED, Some(source.project.as_str()));
                if !self.offer(hit, text_field) {
                    break;
                }
                self.released = true;
            }
        }
    }

    /// Ordnet die aufgenommenen Treffer für die Ausgabe um.
    pub(crate) fn arrange(&mut self, arrange: impl FnOnce(&mut Vec<Value>)) {
        arrange(&mut self.hits);
    }

    /// Hängt die Treffer an die Ausgabe des Werkzeugs. Die `foreign`-Felder
    /// fehlen, wenn das Projekt nichts Fremdes lesen darf.
    ///
    /// # Errors
    /// Die Rechte haben sich während des Lesens geändert; dann darf der
    /// Aufrufer nichts ausliefern.
    pub(crate) fn attach(self, output: &mut Value) -> Result<(), String> {
        if !self.memory.has_foreign() {
            return Ok(());
        }
        if self.released {
            self.memory.recheck()?;
        }
        let mut notice = Vec::new();
        if self.full {
            notice.push(format!(
                "Grenze für fremdes Wissen erreicht: höchstens {MAX_FOREIGN_HITS} Treffer und \
                 {MAX_FOREIGN_TOKENS} Token je Turn."
            ));
        }
        let unavailable = self.unavailable + self.memory.context.unavailable_sources().len();
        if unavailable > 0 {
            notice.push(format!(
                "Nicht verfügbare Quellen für fremdes Wissen: {unavailable}."
            ));
        }
        if let Some(output) = output.as_object_mut() {
            output.insert("foreign".to_owned(), Value::Array(self.hits));
            output.insert(
                "foreign_truncated".to_owned(),
                Value::Bool(self.truncated || self.full),
            );
            if !notice.is_empty() {
                output.insert("foreign_notice".to_owned(), Value::String(notice.join(" ")));
            }
        }
        Ok(())
    }
}

/// Halbiert den Text in `text_field`, bis der ganze Treffer in `room` Bytes
/// passt; `None`, wenn dafür kein Text übrig bliebe.
fn shorten_hit(mut hit: Value, text_field: &str, room: usize) -> Option<Value> {
    let text = hit.get(text_field)?.as_str()?.to_owned();
    if let Some(flag) = hit.get_mut(format!("{text_field}_truncated").as_str()) {
        *flag = Value::Bool(true);
    }
    let mut keep = text.len();
    loop {
        keep /= 2;
        while !text.is_char_boundary(keep) {
            keep -= 1;
        }
        if keep == 0 {
            return None;
        }
        if let Some(slot) = hit.get_mut(text_field) {
            *slot = Value::String(format!("{}…", &text[..keep]));
        }
        if hit.to_string().len() <= room {
            return Some(hit);
        }
    }
}

/// Eine Wurzel mit Profil und Projektordnern für die Tests aller
/// Gedächtniswerkzeuge.
#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_home::project_registry::{
        CreateIsolated, PendingOperation, PolicyChange, SessionInventory, activate_create,
        begin_create, prepare_create, register_ordinary, select_source, update_policy,
    };
    use harw_home::{
        MemoryRequest, ProjectRecord, SessionBinding, UiaPrincipal, discover_project,
        resolve_project_memory,
    };

    /// Leseeinstellungen eines isolierten Projekts.
    #[derive(Clone, Copy, Default)]
    pub(crate) struct Reads {
        pub(crate) general: bool,
        pub(crate) unknown: bool,
        pub(crate) projects: bool,
    }

    pub(crate) struct World {
        _dir: tempfile::TempDir,
        base: PathBuf,
        pub(crate) home: PathBuf,
    }

    fn principal() -> TestResult<UiaPrincipal> {
        UiaPrincipal::profile_root("default").map_err(ctx("principal"))
    }

    impl World {
        pub(crate) fn new() -> TestResult<Self> {
            let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
            let base = std::fs::canonicalize(dir.path()).map_err(ctx("canonical tempdir"))?;
            let home = base.join("home");
            let world = Self {
                _dir: dir,
                base,
                home,
            };
            std::fs::create_dir_all(world.profile()).map_err(ctx("profile"))?;
            Ok(world)
        }

        pub(crate) fn profile(&self) -> PathBuf {
            self.home.join("profiles/default")
        }

        pub(crate) fn folder(&self, name: &str) -> TestResult<PathBuf> {
            let folder = self.base.join(name);
            std::fs::create_dir_all(&folder).map_err(ctx("folder"))?;
            Ok(folder)
        }

        /// Ein aktives isoliertes Projekt samt Anteil.
        pub(crate) fn isolate(
            &self,
            name: &str,
            reads: Reads,
            released: bool,
        ) -> TestResult<ProjectRecord> {
            let request = CreateIsolated {
                folder: self.folder(name)?,
                name: name.to_owned(),
                request_id: format!("request-{name}"),
                principal: principal()?,
                read_general: reads.general,
                include_unknown_origin: reads.unknown,
                read_projects: reads.projects,
                released,
                part_base: self.profile(),
            };
            let record = begin_create(
                &self.home,
                &request,
                &SessionInventory::complete(Vec::new()),
            )
            .map_err(ctx("begin create"))?;
            let Some(PendingOperation::Create { operation, .. }) = &record.pending else {
                return Err(TestError::Missing("open create"));
            };
            prepare_create(&self.home, &record.id, operation).map_err(ctx("prepare create"))?;
            let part =
                PartId::parse(record.part_id(&principal()?).as_str()).map_err(ctx("part id"))?;
            let project = ProjectId::parse(record.id.as_str()).map_err(ctx("project id"))?;
            self.parts()
                .create(&part, &project)
                .map_err(ctx("create part"))?;
            activate_create(&self.home, &record.id, operation).map_err(ctx("activate create"))
        }

        pub(crate) fn parts(&self) -> ProjectPartStore {
            ProjectPartStore::new(project_parts_dir(&self.profile()))
        }

        pub(crate) fn part_dir(&self, record: &ProjectRecord) -> TestResult<PathBuf> {
            Ok(project_parts_dir(&self.profile()).join(record.part_id(&principal()?).as_str()))
        }

        /// Ein registriertes gewöhnliches Projekt, das `source` ausgewählt hat.
        pub(crate) fn reader_of(
            &self,
            name: &str,
            source: &ProjectRecord,
        ) -> TestResult<ProjectRecord> {
            let record = register_ordinary(&self.home, &self.folder(name)?, name)
                .map_err(ctx("register ordinary"))?;
            select_source(
                &self.home,
                &record.id,
                &principal()?,
                record.revision,
                &source.id,
            )
            .map_err(ctx("select source"))
        }

        pub(crate) fn end_release(&self, source: &ProjectRecord) -> TestResult {
            update_policy(
                &self.home,
                &source.id,
                &principal()?,
                source.revision,
                PolicyChange {
                    released: Some(false),
                    ..PolicyChange::default()
                },
            )
            .map_err(ctx("end release"))?;
            Ok(())
        }

        /// Das Projektgedächtnis einer neuen Sitzung im Ordner `name`.
        pub(crate) fn memory(&self, name: &str) -> TestResult<ToolMemory> {
            let folder = self.folder(name)?;
            let context = resolve_project_memory(&MemoryRequest {
                home: self.home.clone(),
                principal: principal()?,
                part_base: self.profile(),
                cwd: folder.clone(),
                project: discover_project(&folder, &[]).map_err(ctx("discover project"))?,
                session: SessionBinding::New,
            })
            .map_err(ctx("resolve project memory"))?;
            Ok(ToolMemory::new(context, &self.home, &self.profile())
                .with_shared_knowledge(Arc::new(self.shared_knowledge())))
        }

        pub(crate) fn shared_knowledge(&self) -> KnowledgeStore {
            KnowledgeStore::new(&self.profile().join("knowledge"))
        }

        /// Verzeichnis der allgemeinen Fakten.
        pub(crate) fn shared_facts(&self) -> PathBuf {
            self.home.join(MEMORIES_DIR)
        }

        pub(crate) fn recall(
            &self,
            name: &str,
            call: MemoryCall<'_>,
            arguments: Value,
        ) -> TestResult<ToolOutput> {
            Ok(recall_in_context(call, &self.roots(name)?, arguments))
        }

        pub(crate) fn record(
            &self,
            name: &str,
            call: MemoryCall<'_>,
            arguments: Value,
        ) -> TestResult<ToolOutput> {
            Ok(record_in_context(call, &self.roots(name)?, arguments))
        }

        /// Die Wurzeln, die eine Montage ohne Projektgedächtnis bände.
        pub(super) fn roots(&self, name: &str) -> TestResult<MemoryRoots> {
            Ok(MemoryRoots {
                project: self
                    .folder(name)?
                    .join(project_dir_name())
                    .join(MEMORIES_DIR),
                global: Some(self.shared_facts()),
            })
        }
    }

    /// Schreibt einen Fakt; `title` wird sein Name.
    pub(crate) fn write_fact(
        dir: &Path,
        scope: FactScope,
        origin: Option<OriginLabel>,
        title: &str,
        text: &str,
    ) -> TestResult {
        let output = record_with(
            serde_json::json!({ "text": text, "title": title, "scope": scope.as_str() }),
            "fixture",
            |scope| {
                let store = FactStore::open(dir, scope).map_err(|error| error.to_string())?;
                Ok(match origin {
                    Some(origin) => store.with_origin(origin),
                    None => store,
                })
            },
        );
        match output {
            ToolOutput::Json { .. } => Ok(()),
            other => Err(TestError::Unexpected(format!("{other:?}"))),
        }
    }

    pub(crate) fn json_of(output: ToolOutput) -> TestResult<Value> {
        match output {
            ToolOutput::Json { content } => Ok(content),
            other => Err(TestError::Unexpected(format!("kein JSON: {other:?}"))),
        }
    }

    pub(crate) fn error_of(output: ToolOutput) -> TestResult<String> {
        match output {
            ToolOutput::Error { message } => Ok(message),
            other => Err(TestError::Unexpected(format!("kein Fehler: {other:?}"))),
        }
    }

    /// Die Werte von `field` aller Einträge unter `key`, sortiert.
    pub(crate) fn values(output: &Value, key: &str, field: &str) -> Vec<String> {
        let mut values: Vec<String> = output[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|hit| hit[field].as_str().map(str::to_owned))
            .collect();
        values.sort();
        values
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{Reads, World, error_of, json_of, values, write_fact};
    use super::*;
    use crate::test_support::golden::{assert_golden, surface};
    use crate::test_support::{TestError, TestResult, ctx};
    use serde_json::json;

    fn roots(global: bool) -> TestResult<(tempfile::TempDir, MemoryRoots)> {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let roots = MemoryRoots {
            project: dir.path().join("project"),
            global: global.then(|| dir.path().join("global")),
        };
        Ok((dir, roots))
    }

    #[test]
    fn test_memory_provider_surface_matches_golden() -> TestResult {
        let provider = MemoryToolProvider::new(PathBuf::from("/x/p"), Some(PathBuf::from("/x/g")));
        assert_golden(
            "memory.json",
            &surface(&provider, Some(MemoryToolProvider::TOOL_PERMISSIONS))?,
        )
    }

    #[test]
    fn test_permissions_and_approval_class() {
        use crate::{AUTO_APPROVED_TOOLS, DefaultApprovalPolicy, tool_permission};
        assert_eq!(
            MemoryToolProvider::TOOL_PERMISSIONS,
            &[
                Some(Permission::ReadWorkspace),
                Some(Permission::WriteWorkspace)
            ]
        );
        assert_eq!(
            tool_permission(MEMORY_RECORD),
            Some(harw_authority::Permission::WriteWorkspace)
        );
        assert_eq!(
            tool_permission(MEMORY_RECALL),
            Some(harw_authority::Permission::ReadWorkspace)
        );
        for tool in MemoryToolProvider::TOOL_NAMES {
            assert!(!AUTO_APPROVED_TOOLS.contains(tool), "{tool}");
            let call = ToolCall {
                id: Default::default(),
                name: ToolName::new(*tool),
                arguments: json!({"scope": "global"}),
            };
            assert!(DefaultApprovalPolicy::requires_explicit_approval(&call));
        }
    }

    #[test]
    fn test_global_record_without_bound_root_is_denied() -> TestResult {
        let (dir, roots) = roots(false)?;
        let message = error_of(execute_record(
            &roots,
            json!({"text": "x", "scope": "global"}),
            "s",
        ))?;
        assert!(message.contains("kein globaler Speicher"), "{message}");
        assert!(!dir.path().join("global").exists());
        Ok(())
    }

    #[test]
    fn test_record_then_recall_round_trip_and_idempotence() -> TestResult {
        let (_dir, roots) = roots(true)?;
        for _ in 0..2 {
            let out = json_of(execute_record(
                &roots,
                json!({"text": "Nutze cargo nextest", "type": "preference"}),
                "s1",
            ))?;
            assert_eq!(out["scope"], "project");
            assert_eq!(out["name"], "nutze-cargo-nextest");
        }
        json_of(execute_record(
            &roots,
            json!({"text": "Globale Vorliebe nextest", "scope": "global"}),
            "s1",
        ))?;
        let out = json_of(execute_recall(&roots, json!({"query": "nextest"})))?;
        let hits = out["hits"].as_array().ok_or(TestError::Missing("hits"))?;
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["scope"], "project");
        assert_eq!(hits[1]["scope"], "global");
        let only_global = json_of(execute_recall(
            &roots,
            json!({"query": "nextest", "scope": "global"}),
        ))?;
        assert_eq!(only_global["hits"].as_array().map(Vec::len), Some(1));
        Ok(())
    }

    #[test]
    fn test_record_redacts_text_name_and_description() -> TestResult {
        let (_dir, roots) = roots(false)?;
        let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
        let out = json_of(execute_record(
            &roots,
            json!({"text": format!("API key ist {secret}")}),
            "s",
        ))?;
        let name = out["name"].as_str().ok_or(TestError::Missing("name"))?;
        assert!(!name.contains("abcdef"), "{name}");
        let store = FactStore::open(&roots.project, FactScope::Project).map_err(ctx("open"))?;
        let fact = store
            .read(name)
            .map_err(ctx("read"))?
            .ok_or(TestError::Missing("fact"))?;
        assert!(!fact.body.contains(secret) && !fact.description.contains(secret));
        let recalled = json_of(execute_recall(&roots, json!({"query": "API key"})))?;
        assert!(!recalled.to_string().contains(secret));
        Ok(())
    }

    #[test]
    fn test_recall_limits_results_and_truncates_body() -> TestResult {
        let (_dir, roots) = roots(false)?;
        for index in 0..8 {
            let body = format!("marker{index} {}", "x".repeat(BODY_CHARS * 2));
            json_of(execute_record(
                &roots,
                json!({"text": body, "title": format!("marker {index}")}),
                "s",
            ))?;
        }
        let out = json_of(execute_recall(
            &roots,
            json!({"query": "marker", "limit": 3}),
        ))?;
        let hits = out["hits"].as_array().ok_or(TestError::Missing("hits"))?;
        assert_eq!(hits.len(), 3);
        assert_eq!(out["truncated"], true);
        for hit in hits {
            assert_eq!(hit["body_truncated"], true);
            let body = hit["body"].as_str().ok_or(TestError::Missing("body"))?;
            assert!(body.chars().count() <= BODY_CHARS + 1);
        }
        let message = error_of(execute_recall(
            &roots,
            json!({"query": "marker", "limit": MAX_LIMIT + 1}),
        ))?;
        assert!(message.contains("limit"), "{message}");
        Ok(())
    }

    #[test]
    fn test_invalid_arguments_are_errors_not_panics() -> TestResult {
        let (_dir, roots) = roots(false)?;
        error_of(execute_recall(&roots, json!({"query": "  "})))?;
        error_of(execute_recall(
            &roots,
            json!({"query": "a", "scope": "nope"}),
        ))?;
        error_of(execute_recall(
            &roots,
            json!({"query": "a", "scope": "global"}),
        ))?;
        error_of(execute_recall(&roots, json!({"bogus": 1})))?;
        error_of(execute_record(&roots, json!({"text": ""}), "s"))?;
        error_of(execute_record(
            &roots,
            json!({"text": "a", "type": "zzz"}),
            "s",
        ))?;
        error_of(execute_record(
            &roots,
            json!({"text": "a", "scope": "all"}),
            "s",
        ))?;
        error_of(execute_record(
            &roots,
            json!({"text": "y".repeat(MAX_TEXT_CHARS + 1)}),
            "s",
        ))?;
        // `all` ohne globale Bindung überspringt Global statt zu scheitern.
        let out = json_of(execute_recall(&roots, json!({"query": "a"})))?;
        assert_eq!(out["global_unavailable"], true);
        Ok(())
    }

    fn names_in(dir: &Path, scope: FactScope) -> TestResult<Vec<String>> {
        let found = existing_facts(dir, scope, &["apfel"], usize::MAX)
            .map_err(TestError::Unexpected)?
            .map_or_else(Vec::new, |(_, facts)| facts);
        Ok(found.into_iter().map(|fact| fact.name).collect())
    }

    /// Ein allgemeiner, ein übernommener und ein unbeschrifteter Fakt sowie
    /// einer im Ordner eines vertrauten Projekts.
    fn seed_foreign_facts(world: &World) -> TestResult {
        let shared = world.shared_facts();
        write_fact(
            &shared,
            FactScope::Global,
            Some(OriginLabel::General),
            "allgemein",
            "Apfel allgemein",
        )?;
        write_fact(
            &shared,
            FactScope::Global,
            None,
            "unbekannt",
            "Apfel ohne Herkunft",
        )?;
        std::fs::write(
            shared.join("facts/uebernommen.md"),
            "---\ndescription: \"Apfel\"\nsources:\n  - \"promoted_from:shop/x\"\n\
             ---\nApfel übernommen\n",
        )
        .map_err(ctx("promoted fact"))?;
        let shop = world.folder("shop")?;
        harw_home::trust_project(&world.home, &shop).map_err(ctx("trust"))?;
        write_fact(
            &shop.join(project_dir_name()).join(MEMORIES_DIR),
            FactScope::Project,
            None,
            "ordner",
            "Apfel im Ordner",
        )
    }

    #[test]
    fn an_ordinary_project_without_sources_behaves_as_before() -> TestResult {
        let world = World::new()?;
        let memory = world.memory("plain")?;
        let roots = world.roots("plain")?;
        for scope in ["project", "global"] {
            json_of(world.record(
                "plain",
                memory.call("s", "t"),
                json!({"text": format!("Apfel {scope}"), "scope": scope}),
            )?)?;
        }
        for scope in [json!(null), json!("all"), json!("project"), json!("global")] {
            let arguments = json!({"query": "apfel", "scope": scope});
            let before = json_of(execute_recall(&roots, arguments.clone()))?;
            let now = json_of(world.recall("plain", memory.call("s", "t"), arguments)?)?;
            assert_eq!(before, now);
            assert!(now.get("foreign").is_none());
        }
        Ok(())
    }

    #[test]
    fn an_isolated_project_records_only_into_its_part() -> TestResult {
        let world = World::new()?;
        let record = world.isolate("garden", Reads::default(), false)?;
        let memory = world.memory("garden")?;
        let call = memory.call("s", "t");

        // Lesen legt nichts an.
        let part = world.part_dir(&record)?.join(MEMORIES_DIR);
        let empty = json_of(world.recall("garden", call, json!({"query": "apfel"}))?)?;
        assert_eq!(empty["hits"], json!([]));
        assert!(!part.exists());

        json_of(world.record("garden", call, json!({"text": "Apfel im Garten"}))?)?;
        assert_eq!(names_in(&part, FactScope::Project)?, ["apfel-im-garten"]);
        let refused = error_of(world.record(
            "garden",
            call,
            json!({"text": "Apfel überall", "scope": "global"}),
        )?)?;
        assert!(refused.contains("globale Gedächtnis"), "{refused}");
        assert!(!world.shared_facts().exists());
        assert!(!world.roots("garden")?.project.exists());

        let own = json_of(world.recall("garden", call, json!({"query": "apfel"}))?)?;
        assert_eq!(values(&own, "hits", "name"), ["apfel-im-garten"]);
        Ok(())
    }

    /// Sitzung und Turn kommen aus dem Kontext des Aufrufs, das Ziel aus dem
    /// Projektgedächtnis des Providers.
    #[tokio::test]
    async fn the_provider_passes_its_project_memory_on() -> TestResult {
        use harw_authority::{
            PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
        };
        use harw_extension_api::contributors::ToolProvider;
        use harw_types::{SessionId, TenantId, TurnId, WorkspaceId};
        let world = World::new()?;
        let record = world.isolate("garden", Reads::default(), false)?;
        let tenant = TenantId::from_str("test-tenant");
        let workspace = WorkspaceId::from_str("project");
        let registry = WorkspaceRegistry::build(
            &world.home,
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root: world.profile(),
            }],
        )
        .map_err(ctx("registry"))?;
        let binding = registry
            .resolve(&tenant, &workspace)
            .map_err(ctx("binding"))?;
        let context = ToolExecutionContext::new(
            SessionId::new(),
            TurnId::new(),
            SandboxSpec::from_resolved(
                binding,
                PermissionSet::from_policy(vec![harw_authority::Permission::WriteWorkspace]),
            ),
        );
        let roots = world.roots("garden")?;
        let provider = MemoryToolProvider::new(roots.project.clone(), roots.global)
            .with_project_memory(Some(world.memory("garden")?));
        let executor = provider
            .executor(&ToolName::new(MEMORY_RECORD))
            .ok_or(TestError::Missing("executor"))?;
        let call = ToolCall {
            id: Default::default(),
            name: ToolName::new(MEMORY_RECORD),
            arguments: json!({"text": "Apfel im Garten"}),
        };
        json_of(
            executor
                .execute(&context, &call)
                .await
                .map_err(ctx("execute"))?,
        )?;
        let part = world.part_dir(&record)?.join(MEMORIES_DIR);
        assert_eq!(names_in(&part, FactScope::Project)?, ["apfel-im-garten"]);
        assert!(!roots.project.exists());
        Ok(())
    }

    #[test]
    fn a_deleted_part_refuses_without_paths() -> TestResult {
        let world = World::new()?;
        let record = world.isolate("garden", Reads::default(), false)?;
        let memory = world.memory("garden")?;
        let part = PartId::parse(
            memory
                .context
                .part()
                .ok_or(TestError::Missing("part"))?
                .as_str(),
        )
        .map_err(ctx("part id"))?;
        let project = ProjectId::parse(record.id.as_str()).map_err(ctx("project id"))?;
        world
            .parts()
            .begin_delete(&part, &project)
            .map_err(ctx("begin delete"))?;
        let refused =
            error_of(world.record("garden", memory.call("s", "t"), json!({"text": "Apfel"}))?)?;
        assert!(!refused.contains(part.as_str()), "{refused}");
        assert!(!refused.contains(&world.home.display().to_string()));
        let shown = format!("{memory:?}");
        assert!(!shown.contains(part.as_str()), "{shown}");
        Ok(())
    }

    #[test]
    fn each_setting_opens_only_its_own_origins() -> TestResult {
        const NONE: &[&str] = &[];
        const ALL: [&str; 4] = ["allgemein", "ordner", "uebernommen", "unbekannt"];
        for (general, unknown, projects, expected) in [
            (false, false, false, NONE),
            (true, false, false, &["allgemein"][..]),
            (true, true, false, &["allgemein", "unbekannt"][..]),
            (false, false, true, &["ordner", "uebernommen"][..]),
            (true, true, true, &ALL[..]),
        ] {
            let world = World::new()?;
            seed_foreign_facts(&world)?;
            let reads = Reads {
                general,
                unknown,
                projects,
            };
            world.isolate("garden", reads, false)?;
            let memory = world.memory("garden")?;
            let output = json_of(world.recall(
                "garden",
                memory.call("s", "t"),
                json!({"query": "apfel"}),
            )?)?;
            assert_eq!(values(&output, "foreign", "name"), expected);
            assert_eq!(output["hits"], json!([]));
            assert_eq!(output["global_unavailable"], json!(expected.is_empty()));
            let only_foreign = world.recall(
                "garden",
                memory.call("s", "t2"),
                json!({"query": "apfel", "scope": "global"}),
            )?;
            if expected.is_empty() {
                assert!(output.get("foreign").is_none());
                error_of(only_foreign)?;
            } else {
                // Verborgene Einträge ändern weder Zahl noch Hinweis.
                assert_eq!(output["foreign_truncated"], json!(false));
                assert!(output.get("foreign_notice").is_none());
                let only_foreign = json_of(only_foreign)?;
                assert_eq!(values(&only_foreign, "foreign", "name"), expected);
            }
        }
        Ok(())
    }

    #[test]
    fn long_foreign_facts_stay_within_the_turn_budget() -> TestResult {
        let world = World::new()?;
        for index in 0..4 {
            write_fact(
                &world.shared_facts(),
                FactScope::Global,
                Some(OriginLabel::General),
                &format!("lang-{index}"),
                &format!("Apfel {index} {}", "ä ".repeat(900)),
            )?;
        }
        let reads = Reads {
            general: true,
            ..Reads::default()
        };
        world.isolate("garden", reads, false)?;
        let memory = world.memory("garden")?;
        for turn in ["t1", "t2"] {
            let output = json_of(world.recall(
                "garden",
                memory.call("s", turn),
                json!({"query": "apfel"}),
            )?)?;
            let hits = output["foreign"]
                .as_array()
                .ok_or(TestError::Missing("foreign"))?;
            let bytes: usize = hits.iter().map(|hit| hit.to_string().len()).sum();
            assert!(!hits.is_empty());
            assert!(bytes <= MAX_FOREIGN_BYTES, "{bytes}");
            assert_eq!(output["foreign_truncated"], json!(true));
            assert!(output["foreign_notice"].is_string());
        }
        Ok(())
    }

    #[test]
    fn a_released_source_records_the_reader_and_binds_later_writes() -> TestResult {
        let world = World::new()?;
        let source = world.isolate("garden", Reads::default(), true)?;
        let part_dir = world.part_dir(&source)?;
        write_fact(
            &part_dir.join(MEMORIES_DIR),
            FactScope::Project,
            None,
            "beet",
            "Apfel im Beet",
        )?;
        let reader = world.reader_of("shop", &source)?;
        let memory = world.memory("shop")?;
        let call = memory.call("s", "t");

        // Ohne Treffer wird niemand Leser.
        json_of(world.recall("shop", call, json!({"query": "birne"}))?)?;
        let sources_read = || memory.released_reads_of("s").map_err(TestError::Unexpected);
        assert!(sources_read()?.is_empty());

        let output = json_of(world.recall("shop", call, json!({"query": "apfel"}))?)?;
        assert_eq!(values(&output, "foreign", "name"), ["beet"]);
        assert_eq!(values(&output, "foreign", "source"), [SOURCE_RELEASED]);
        assert_eq!(values(&output, "foreign", "project"), [source.id.as_str()]);
        assert_eq!(sources_read()?.len(), 1);

        json_of(world.record("shop", call, json!({"text": "Apfel gelernt"}))?)?;
        let normal = world.roots("shop")?.project;
        assert!(names_in(&normal, FactScope::Project)?.is_empty());
        let area = part_dir.join("readers").join(reader.id.as_str());
        assert_eq!(
            names_in(&area.join(MEMORIES_DIR), FactScope::Project)?,
            ["apfel-gelernt"]
        );
        error_of(world.record(
            "shop",
            call,
            json!({"text": "Apfel überall", "scope": "global"}),
        )?)?;
        let again = json_of(world.recall("shop", call, json!({"query": "apfel"}))?)?;
        assert_eq!(values(&again, "foreign", "name"), ["apfel-gelernt", "beet"]);

        world.end_release(&source)?;
        error_of(world.recall("shop", call, json!({"query": "apfel"}))?)?;
        for memory in [memory.clone(), world.memory("shop")?] {
            error_of(world.record(
                "shop",
                memory.call("s", "t"),
                json!({"text": "Apfel danach"}),
            )?)?;
        }
        assert!(names_in(&normal, FactScope::Project)?.is_empty());
        assert!(names_in(&world.shared_facts(), FactScope::Global)?.is_empty());

        // Eine Sitzung, die nie gelesen hat, schreibt weiter normal.
        let fresh = world.memory("shop")?;
        json_of(world.record(
            "shop",
            fresh.call("s2", "t"),
            json!({"text": "Apfel normal"}),
        )?)?;
        assert_eq!(names_in(&normal, FactScope::Project)?, ["apfel-normal"]);
        Ok(())
    }

    /// Merkt sich, wie viele Leser es bei jedem Aufruf schon gab.
    struct RecordingDelivery {
        parts: ProjectPartStore,
        allow: bool,
        readers_seen: Mutex<Vec<usize>>,
    }

    impl ReleasedDelivery for RecordingDelivery {
        fn admit(&self, _session: &str, source: &ReleasedSource) -> Result<(), String> {
            let part = PartId::parse(source.part.as_str()).map_err(|error| error.to_string())?;
            let record = self.parts.load(&part).map_err(|error| error.to_string())?;
            let readers = record.map_or(0, |record| record.readers().len());
            self.readers_seen
                .lock()
                .map_err(|error| error.to_string())?
                .push(readers);
            if self.allow {
                Ok(())
            } else {
                Err("nicht festgehalten".to_owned())
            }
        }
    }

    #[test]
    fn a_delivery_is_admitted_before_the_reader_is_recorded() -> TestResult {
        for allow in [true, false] {
            let world = World::new()?;
            let source = world.isolate("garden", Reads::default(), true)?;
            write_fact(
                &world.part_dir(&source)?.join(MEMORIES_DIR),
                FactScope::Project,
                None,
                "beet",
                "Apfel im Beet",
            )?;
            world.reader_of("shop", &source)?;
            let delivery = Arc::new(RecordingDelivery {
                parts: world.parts(),
                allow,
                readers_seen: Mutex::new(Vec::new()),
            });
            let hook: Arc<dyn ReleasedDelivery> = delivery.clone();
            let memory = world.memory("shop")?.with_released_delivery(hook);
            let output =
                json_of(world.recall("shop", memory.call("s", "t"), json!({"query": "apfel"}))?)?;

            let seen = delivery
                .readers_seen
                .lock()
                .map_err(|_| TestError::Missing("readers seen"))?
                .clone();
            assert_eq!(seen, [0]);
            let recorded = memory
                .released_reads_of("s")
                .map_err(TestError::Unexpected)?;
            if allow {
                assert_eq!(values(&output, "foreign", "name"), ["beet"]);
                assert_eq!(recorded.len(), 1);
            } else {
                assert_eq!(output["foreign"], json!([]));
                assert!(!output.to_string().contains("Beet"), "{output}");
                assert!(
                    output["foreign_notice"]
                        .as_str()
                        .is_some_and(|notice| notice.contains(": 1.")),
                    "{output}"
                );
                assert!(recorded.is_empty());
            }
        }
        Ok(())
    }
}
