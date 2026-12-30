//! `PalaceToolProvider` — die lesenden Modell-Werkzeuge des Palace
//! (`docs/design/knowledge-surfaces.md` §2.2/§2.3, Runde 4 D4):
//! `palace.search` und `palace.recall`.
//!
//! # Verantwortung
//! Agenten dürfen den Palace **lesen** — und zwar nur geteiltes, durch den
//! Review-Gate gegangenes Wissen. Beide Werkzeuge sehen ausschließlich
//! Knoten, für die [`harw_knowledge::memory::palace::is_agent_readable`]
//! gilt: Art `PalaceNode`, Status `established`, Sichtbarkeit
//! `OperatorOnly` (die Sichtbarkeit des Operator-Promote-Pfads).
//! `provisional` und `superseded` Knoten, Themen, Diary, Workbench und alle
//! übrigen Flächen bleiben unsichtbar — auch über Backlink-Hops, weil die
//! Suche auf einem eigens gefilterten Teil-Index läuft
//! ([`agent_view`]), der nur solche Knoten enthält.
//!
//! - `palace.search {query, limit?}` — Stichwortsuche (BM25-lite aus
//!   `harw_knowledge::memory::recall`), ohne Hops; je Treffer Id, Titel,
//!   Score und ein kurzer Ausschnitt.
//! - `palace.recall {query, max_hops?, limit?}` — derselbe Recall mit
//!   begrenzter Backlink-Expansion (höchstens [`MAX_RECALL_HOPS`] Hops);
//!   liefert die Bodies (je gekürzt) samt Hop-Pfad und ausgehenden Links.
//!
//! # Projektgedächtnis (Plan 24)
//! Mit [`ToolMemory`] ([`PalaceToolProvider::with_project_memory`]) liest ein
//! isoliertes Projekt den Palace seines Anteils. Erlaubte fremde Knoten stehen
//! getrennt unter `foreign`, mit Quelle und gemeinsamem Turn-Budget. Der Filter
//! nach Herkunft wirkt vor der Suche, weil BM25 vom ganzen Bestand abhängt;
//! Links und Hops bleiben je Speicher unter sich.
//!
//! # Rechteklasse: read-only
//! Keine Wirkung auf den Workspace, kein Netz, kein Prozess; nur beim Lesen
//! eines freigegebenen Anteils wird die Sitzung dort als Leserin verzeichnet
//! (harness-eigener Zustand). Darum
//! [`Permission::ReadWorkspace`] und `parallel_safe`. Die Ausgabe ist
//! gedeckelt ([`MAX_OUTPUT_CHARS`], Treffer- und Hop-Obergrenzen), sodass
//! das Werkzeug nie zum unbegrenzten Kontext-Dump wird (§2.3).
//!
//! # Nebenläufigkeit
//! Jede Anfrage liest die aktuelle Palace-Fläche und filtert sie vor der
//! Suche nach Freigabe und Herkunft. Die Auswahl ist kein atomarer Snapshot.
//!
//! # Fehler
//! Kein Aufruf gibt `Err` zurück: ungültige Argumente und Speicherfehler
//! werden als [`ToolOutput::error`] gemeldet.

use std::collections::BTreeMap;
use std::sync::Arc;

use harw_extension_api::{
    ToolCall, ToolExecutionContext, ToolExecutor, ToolExecutorFuture, ToolName, ToolOutput,
    ToolSpec,
};
use harw_home::PartLayout;
use harw_knowledge::memory::palace::{
    MAX_DIRECT_LINKS, TITLE_KEY, alias_targets, navigation_revision, visible_navigation,
};
#[cfg(test)]
use harw_knowledge::memory::palace::scan_wikilinks;
use harw_knowledge::memory::recall::{
    KeywordRanker, RankedCandidate, RecallRanker, RecallResult, search_with as ranked_search,
};
use harw_knowledge::{
    ArtifactId, ArtifactKind, KnowledgeArtifact, KnowledgeIndex, KnowledgeStore, RecallQuery,
    VisibilityScope,
};
use harw_tools::args::parse_args;
use harw_tools::schema_helpers::{object_schema, property};
use harw_tools::{FunctionToolSpec, JsonSchemaType, Permission};
use serde::Deserialize;

use crate::memory_tools::{FoundHits, MemoryCall, ToolMemory, guarded, mark_origin};

/// Name des Such-Werkzeugs.
pub const PALACE_SEARCH: &str = "palace.search";

/// Name des Recall-Werkzeugs.
pub const PALACE_RECALL: &str = "palace.recall";

/// Vorgabe für `limit`.
const DEFAULT_LIMIT: usize = 5;

/// Obergrenze für `limit` bei `palace.search`.
const MAX_SEARCH_LIMIT: usize = 20;

/// Obergrenze für `limit` bei `palace.recall` (liefert Bodies, daher enger).
const MAX_RECALL_LIMIT: usize = 10;

/// Vorgabe für `max_hops` bei `palace.recall`.
const DEFAULT_RECALL_HOPS: u8 = 1;

/// Obergrenze für `max_hops` bei `palace.recall`.
pub const MAX_RECALL_HOPS: u8 = 2;

/// Länge eines Such-Ausschnitts (Unicode-Zeichen).
const SNIPPET_CHARS: usize = 240;

/// Länge eines Recall-Bodys je Knoten (Unicode-Zeichen).
const RECALL_BODY_CHARS: usize = 2_000;

/// Gesamtdeckel der Textmenge (Ausschnitte bzw. Bodies) je Aufruf.
pub const MAX_OUTPUT_CHARS: usize = 12_000;

/// Die Palace-Lesewerkzeuge über einem geteilten Wissensspeicher.
#[derive(Debug, Clone)]
pub struct PalaceToolProvider {
    store: Arc<KnowledgeStore>,
    memory: Option<ToolMemory>,
}

impl PalaceToolProvider {
    /// Baut den Provider über dem Speicher der Montage.
    ///
    /// # Argumente
    /// - `store` (`Arc<KnowledgeStore>`): derselbe Speicher, den
    ///   `RuntimeServices::knowledge_store` auf Slash/Modell-Werkzeug legt.
    #[must_use]
    pub fn new(store: Arc<KnowledgeStore>) -> Self {
        Self {
            store,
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

    /// Read a complete direct relation for local structured review. Require
    /// the same own-project mount as other native knowledge reads. General,
    /// released and shared-project read rights never expand this selection.
    /// The caller still owns job, disclosure and purpose authorization.
    ///
    /// # Errors
    /// Refuses unmounted, changed, foreign or inaccessible project stores.
    pub fn native_project_links(
        &self,
        project: &harw_knowledge::OriginProjectId,
        node: &ArtifactId,
        revision: &str,
    ) -> Result<Vec<(ArtifactId, String)>, harw_knowledge::memory::palace::RelationReadError> {
        use harw_knowledge::memory::palace::{RelationReadError, reviewed_direct_links};
        let memory = self.memory.as_ref().ok_or(RelationReadError::Denied)?;
        let filter = memory.native_diary_filter(&self.store).map_err(|_| RelationReadError::Denied)?;
        if !filter.allows(&harw_knowledge::KnowledgeOrigin::Project(project.clone())) {
            return Err(RelationReadError::Denied);
        }
        let links = reviewed_direct_links(&self.store, project, node, revision);
        if memory.native_diary_filter(&self.store).ok().as_ref() != Some(&filter) {
            return Err(RelationReadError::Denied);
        }
        links
    }
}

// Beide Palace-Werkzeuge lesen nur (`ReadWorkspace`) und sind parallelsicher.
harw_tools::tool_provider! {
    impl for PalaceToolProvider as provider, parallel_safe: all {
        PALACE_SEARCH => {
            spec: search_spec(),
            permission: Permission::ReadWorkspace,
            executor: PalaceExecutor {
                store: Arc::clone(&provider.store),
                memory: provider.memory.clone(),
                tool: PalaceTool::Search,
            },
        },
        PALACE_RECALL => {
            spec: recall_spec(),
            permission: Permission::ReadWorkspace,
            executor: PalaceExecutor {
                store: Arc::clone(&provider.store),
                memory: provider.memory.clone(),
                tool: PalaceTool::Recall,
            },
        },
    }
}

fn search_spec() -> ToolSpec {
    let mut props = BTreeMap::new();
    props.insert(
        "query".to_owned(),
        property(JsonSchemaType::String, "Exakte palace/ID, Titel, alias:Name oder Stichwörter."),
    );
    props.insert(
        "limit".to_owned(),
        property(
            JsonSchemaType::Integer,
            "Höchstzahl Treffer (1–20, Vorgabe 5).",
        ),
    );
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(PALACE_SEARCH),
        description: "Durchsucht den Palace — das geprüfte, geteilte Langzeitwissen \
             (nur Knoten mit Status established). Liefert Id, Titel, Score und einen \
             kurzen Ausschnitt je Treffer; den Inhalt holt palace.recall. Nur lesend."
            .to_owned(),
        parameters: object_schema(props, &["query"]),
        strict: true,
    })
}

fn recall_spec() -> ToolSpec {
    let mut props = BTreeMap::new();
    props.insert(
        "query".to_owned(),
        property(JsonSchemaType::String, "Exakte palace/ID, Titel, alias:Name oder Stichwörter."),
    );
    props.insert(
        "max_hops".to_owned(),
        property(
            JsonSchemaType::Integer,
            "Wie viele Backlink-Hops vom Treffer aus mitgenommen werden (0–2, Vorgabe 1).",
        ),
    );
    props.insert(
        "limit".to_owned(),
        property(
            JsonSchemaType::Integer,
            "Höchstzahl Knoten insgesamt (1–10, Vorgabe 5).",
        ),
    );
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(PALACE_RECALL),
        description: "Ruft Wissen aus dem Palace ab (nur established): die passenden Knoten \
             mit Inhalt (gekürzt), ausgehenden Links und über Backlinks verbundene Knoten \
             bis zur Hop-Grenze. IDs und Revisionen identifizieren den Treffer. Links sind Navigationshinweise. Eigenschaften gelten nur für ihren Quellknoten."
            .to_owned(),
        parameters: object_schema(props, &["query"]),
        strict: true,
    })
}

/// Welches der beiden Werkzeuge ein Executor bedient.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PalaceTool {
    Search,
    Recall,
}

struct PalaceExecutor {
    store: Arc<KnowledgeStore>,
    memory: Option<ToolMemory>,
    tool: PalaceTool,
}

impl ToolExecutor for PalaceExecutor {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        let arguments = call.arguments.clone();
        let session = context.session_id().to_string();
        let turn = context.turn_id().to_string();
        Box::pin(async move {
            Ok(match &self.memory {
                None => match self.tool {
                    PalaceTool::Search => execute_search(&self.store, arguments),
                    PalaceTool::Recall => execute_recall(&self.store, arguments),
                },
                Some(memory) => execute_in_context(
                    memory.call(&session, &turn),
                    &self.store,
                    self.tool,
                    arguments,
                ),
            })
        })
    }
}

/// Beide Werkzeuge mit aufgelöstem Projektgedächtnis.
fn execute_in_context(
    call: MemoryCall<'_>,
    store: &KnowledgeStore,
    tool: PalaceTool,
    arguments: serde_json::Value,
) -> ToolOutput {
    let name = match tool {
        PalaceTool::Search => PALACE_SEARCH,
        PalaceTool::Recall => PALACE_RECALL,
    };
    let output = guarded(
        Some(call.memory),
        name,
        |memory| memory.check_knowledge_read(store),
        || match tool {
            PalaceTool::Search => search_with(store, Some(call), arguments),
            PalaceTool::Recall => recall_with(store, Some(call), arguments),
        },
    );
    if call.memory.check_knowledge_read(store).is_err() {
        return ToolOutput::error(format!("{name}: Lesefreigabe nicht mehr gültig"));
    }
    output
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecallArgs {
    query: String,
    #[serde(default)]
    max_hops: Option<u8>,
    #[serde(default)]
    limit: Option<usize>,
}

/// Der Teil-Index, den Agenten sehen: nur [`harw_knowledge::memory::palace::is_agent_readable`]-Knoten.
///
/// # Beschreibung
/// Weil der Teil-Index ausschließlich freigegebene Knoten enthält, kann
/// weder die direkte Suche noch die Backlink-Expansion einen `provisional`
/// oder `superseded` Knoten (oder eine andere Fläche) erreichen. Alle
/// enthaltenen Knoten sind `OperatorOnly`; der Recall läuft darum mit
/// diesem Scope — die eigentliche Zugriffsentscheidung ist der Filter hier.
fn agent_view(store: &KnowledgeStore) -> Result<KnowledgeIndex, String> {
    palace_for(store, &harw_knowledge::OriginFilter::any())
}

fn palace_for(store: &KnowledgeStore, filter: &harw_knowledge::OriginFilter) -> Result<KnowledgeIndex, String> {
    let visible = KnowledgeIndex::readable_palace(store, filter)
        .map_err(|_| "Palace nicht verfügbar".to_owned())?;
    Ok(visible_navigation(&visible))
}

/// Hängt die fremden Knoten an `output`. `find` durchsucht je Speicher einen
/// eigenen Teil-Index: gleiche Ids in zwei Speichern sind verschiedene Knoten.
fn attach_foreign(
    call: MemoryCall<'_>,
    limit: usize,
    text_field: &str,
    output: &mut serde_json::Value,
    find: impl Fn(&KnowledgeIndex) -> Result<FoundHits, String>,
) -> Result<(), String> {
    let mut foreign = call.foreign(limit);
    foreign.add_shared(text_field, |store, filter| {
        let view = palace_for(store, filter)?;
        let mut found = find(&view)?;
        for hit in &mut found.hits {
            let origin = hit["id"]
                .as_str()
                .and_then(|id| view.get(&ArtifactId::new(id)))
                .map(|node| node.frontmatter.origin())
                .unwrap_or_default();
            mark_origin(hit, &origin);
        }
        Ok(found)
    });
    foreign.add_released(text_field, |dir| {
        let knowledge = PartLayout::at(dir.to_path_buf()).knowledge;
        find(&agent_view(&KnowledgeStore::new(&knowledge))?)
    });
    foreign.attach(output)
}

/// Titel eines Knotens (`extra.title`, sonst die Id).
fn node_title(node: &KnowledgeArtifact) -> &str {
    node.frontmatter
        .extra
        .get(TITLE_KEY)
        .and_then(serde_json::Value::as_str)
        .unwrap_or(node.id.as_str())
}

/// Kürzt `text` auf höchstens `max` Unicode-Zeichen (mit `…`).
fn clamp_chars(text: &str, max: usize) -> (String, bool) {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(max) {
        None => (trimmed.to_owned(), false),
        Some((cut, _)) => (format!("{}…", &trimmed[..cut]), true),
    }
}

/// Prüft eine optionale Schranke gegen `1..=max`.
fn bounded(value: Option<usize>, default: usize, max: usize, field: &str) -> Result<usize, String> {
    let value = value.unwrap_or(default);
    if value == 0 || value > max {
        return Err(format!("{field} muss zwischen 1 und {max} liegen"));
    }
    Ok(value)
}

/// Baut die Recall-Anfrage über dem Agenten-Teil-Index.
fn palace_query(text: &str, max_hops: u8, limit: usize) -> RecallQuery {
    let mut query = RecallQuery::new(text.trim(), VisibilityScope::OperatorOnly);
    query.kinds = vec![ArtifactKind::PalaceNode];
    query.max_hops = max_hops;
    query.max_artifacts = limit;
    query
}

/// Exact identity, then exact display titles and reviewed alias references.
/// An explicit unknown ID or alias never falls through to fuzzy matching.
/// The ranker receives the same prefiltered view as backlink traversal.
struct Navigation<'a> {
    aliases: BTreeMap<ArtifactId, &'a KnowledgeArtifact>,
}

impl<'a> Navigation<'a> {
    fn new(view: &'a KnowledgeIndex, query: &str) -> Self {
        let mut aliases = BTreeMap::new();
        let text = query.trim();
        if !text.starts_with("palace/") {
            let label = text.strip_prefix("alias:").unwrap_or(text).trim();
            let mut sources: Vec<_> = view.iter().collect();
            sources.sort_by(|a, b| a.id.cmp(&b.id));
            for source in sources {
                for target in alias_targets(source, label) {
                    aliases.entry(target).or_insert(source);
                }
            }
        }
        Self { aliases }
    }

    fn witness(&self, id: &ArtifactId) -> Option<serde_json::Value> {
        let source = self.aliases.get(id)?;
        Some(serde_json::json!({
            "id": source.id.as_str(),
            "revision": navigation_revision(source)?,
        }))
    }
}

impl RecallRanker for Navigation<'_> {
    fn rank(&self, query: &RecallQuery, candidates: &[&KnowledgeArtifact]) -> Vec<RankedCandidate> {
        let text = query.text.trim();
        let by_id = text.starts_with("palace/");
        let by_alias = text.starts_with("alias:");
        let exact: Vec<_> = candidates.iter().enumerate().filter_map(|(index, node)| {
            let matched = if by_id {
                node.id.as_str() == text
            } else {
                (!by_alias && node_title(node) == text) || self.aliases.contains_key(&node.id)
            };
            matched.then_some(RankedCandidate { index, score: 1.0 })
        }).collect();
        if by_id || by_alias || !exact.is_empty() { return exact; }
        KeywordRanker.rank(query, candidates)
    }
}

fn navigate<'a>(
    view: &'a KnowledgeIndex, text: &str, hops: u8, limit: usize,
) -> Result<(RecallResult, Navigation<'a>), String> {
    let navigation = Navigation::new(view, text);
    let query = palace_query(text, hops, limit);
    let result = ranked_search(view, &query, &navigation).map_err(|error| error.to_string())?;
    Ok((result, navigation))
}

/// Charge the complete returned row, including escaped strings, identifiers,
/// navigation and revision fields. Refuse an oversized row as a unit.
fn charge(row: &serde_json::Value, remaining: &mut usize) -> bool {
    let Some(rest) = remaining.checked_sub(row.to_string().chars().count()) else {
        return false;
    };
    *remaining = rest;
    true
}

/// Kern von `palace.search` (testbar ohne Sandbox-Kontext).
fn execute_search(store: &KnowledgeStore, arguments: serde_json::Value) -> ToolOutput {
    search_with(store, None, arguments)
}

fn search_with(
    store: &KnowledgeStore,
    call: Option<MemoryCall<'_>>,
    arguments: serde_json::Value,
) -> ToolOutput {
    let args: SearchArgs = match parse_args(PALACE_SEARCH, &arguments) {
        Ok(args) => args,
        Err(out) => return out,
    };
    if args.query.trim().is_empty() {
        return ToolOutput::error(format!("{PALACE_SEARCH}: query ist leer"));
    }
    let limit = match bounded(args.limit, DEFAULT_LIMIT, MAX_SEARCH_LIMIT, "limit") {
        Ok(limit) => limit,
        Err(error) => return ToolOutput::error(format!("{PALACE_SEARCH}: {error}")),
    };
    let view = match agent_view(store) {
        Ok(view) => view,
        Err(error) => return ToolOutput::error(format!("{PALACE_SEARCH}: {error}")),
    };
    let find = |view: &KnowledgeIndex| find_snippets(view, &args.query, limit);
    let FoundHits { hits, truncated } = match find(&view) {
        Ok(found) => found,
        Err(error) => return ToolOutput::error(format!("{PALACE_SEARCH}: {error}")),
    };
    let mut output = serde_json::json!({ "hits": hits, "truncated": truncated });
    if let Some(call) = call
        && let Err(error) = attach_foreign(call, limit, "snippet", &mut output, find)
    {
        return ToolOutput::error(format!("{PALACE_SEARCH}: {error}"));
    }
    ToolOutput::json(output)
}

/// Die Treffer von `palace.search` in einem Teil-Index.
fn find_snippets(view: &KnowledgeIndex, query: &str, limit: usize) -> Result<FoundHits, String> {
    let (result, navigation) = navigate(view, query, 0, limit)?;
    let mut budget = MAX_OUTPUT_CHARS;
    let mut truncated = result.truncated;
    let mut hits = Vec::new();
    for hit in &result.hits {
        let Some(node) = view.get(&hit.artifact.id) else {
            continue;
        };
        if budget == 0 {
            truncated = true;
            break;
        }
        let (snippet, clipped) = clamp_chars(&node.body, SNIPPET_CHARS.min(budget));
        let row = serde_json::json!({
            "revision": navigation_revision(node),
            "alias_source": navigation.witness(&node.id),
            "snippet_truncated": clipped,
            "id": node.id.as_str(),
            "title": node_title(node),
            "score": hit.score,
            "snippet": snippet,
        });
        if !charge(&row, &mut budget) { truncated = true; break; }
        hits.push(row);
    }
    Ok(FoundHits { hits, truncated })
}

/// Kern von `palace.recall` (testbar ohne Sandbox-Kontext).
fn execute_recall(store: &KnowledgeStore, arguments: serde_json::Value) -> ToolOutput {
    recall_with(store, None, arguments)
}

fn recall_with(
    store: &KnowledgeStore,
    call: Option<MemoryCall<'_>>,
    arguments: serde_json::Value,
) -> ToolOutput {
    let args: RecallArgs = match parse_args(PALACE_RECALL, &arguments) {
        Ok(args) => args,
        Err(out) => return out,
    };
    if args.query.trim().is_empty() {
        return ToolOutput::error(format!("{PALACE_RECALL}: query ist leer"));
    }
    let max_hops = args.max_hops.unwrap_or(DEFAULT_RECALL_HOPS);
    if max_hops > MAX_RECALL_HOPS {
        return ToolOutput::error(format!(
            "{PALACE_RECALL}: max_hops muss zwischen 0 und {MAX_RECALL_HOPS} liegen"
        ));
    }
    let limit = match bounded(args.limit, DEFAULT_LIMIT, MAX_RECALL_LIMIT, "limit") {
        Ok(limit) => limit,
        Err(error) => return ToolOutput::error(format!("{PALACE_RECALL}: {error}")),
    };
    let view = match agent_view(store) {
        Ok(view) => view,
        Err(error) => return ToolOutput::error(format!("{PALACE_RECALL}: {error}")),
    };
    let find = |view: &KnowledgeIndex| find_nodes(view, &args.query, max_hops, limit);
    let FoundHits { hits, truncated } = match find(&view) {
        Ok(found) => found,
        Err(error) => return ToolOutput::error(format!("{PALACE_RECALL}: {error}")),
    };
    let mut output = serde_json::json!({
        "nodes": hits,
        "max_hops": max_hops,
        "truncated": truncated,
    });
    if let Some(call) = call
        && let Err(error) = attach_foreign(call, limit, "body", &mut output, find)
    {
        return ToolOutput::error(format!("{PALACE_RECALL}: {error}"));
    }
    ToolOutput::json(output)
}

/// Die Knoten von `palace.recall` in einem Teil-Index.
fn find_nodes(
    view: &KnowledgeIndex,
    query: &str,
    max_hops: u8,
    limit: usize,
) -> Result<FoundHits, String> {
    let (result, navigation) = navigate(view, query, max_hops, limit)?;
    let mut budget = MAX_OUTPUT_CHARS;
    let mut truncated = result.truncated;
    let mut nodes = Vec::new();
    for hit in &result.hits {
        let Some(node) = view.get(&hit.artifact.id) else {
            continue;
        };
        if budget == 0 {
            truncated = true;
            break;
        }
        let (body, clipped) = clamp_chars(&node.body, RECALL_BODY_CHARS.min(budget));
        truncated |= clipped;
        // A path is a navigation trace. Only one-hop references explicitly
        // declared by this node appear in its edge list. No property copying.
        let links = &node.frontmatter.links;
        let omitted = links.len() > MAX_DIRECT_LINKS;
        truncated |= omitted;
        let targets: Vec<_> = links.iter().take(MAX_DIRECT_LINKS).collect();
        let target_revisions: Vec<_> = targets.iter().map(|id| {
            view.get(id).and_then(navigation_revision)
        }).collect();
        let via: Vec<_> = hit.hop_path.iter().map(|id| id.as_str()).collect();
        let row = serde_json::json!({
            "id": node.id.as_str(),
            "revision": navigation_revision(node),
            "title": node_title(node),
            "alias_source": navigation.witness(&node.id),
            "score": hit.score,
            "via": via,
            "links": targets.iter().map(|id| id.as_str()).collect::<Vec<_>>(),
            "link_revisions": target_revisions,
            "links_truncated": omitted,
            "body": body,
            "body_truncated": clipped,
        });
        if !charge(&row, &mut budget) { truncated = true; break; }
        nodes.push(row);
    }
    Ok(FoundHits {
        hits: nodes,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_extension_api::contributors::ToolProvider;
    use harw_knowledge::memory::palace::{PalaceStatus, set_status};
    use harw_knowledge::memory::topic;
    use harw_knowledge::{AgentId, Frontmatter, KnowledgeOrigin, OriginProjectId};

    fn temporary_store(label: &str) -> TestResult<Arc<KnowledgeStore>> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(ctx("system clock is after epoch"))?
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "harw-registry-palace-{label}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).map_err(ctx("create root"))?;
        Ok(Arc::new(KnowledgeStore::new(&root)))
    }

    fn write_node(
        store: &KnowledgeStore,
        slug: &str,
        status: PalaceStatus,
        visibility: VisibilityScope,
        body: &str,
    ) -> TestResult {
        let mut frontmatter = Frontmatter::new(
            AgentId::new("operator"),
            visibility,
            jiff::Timestamp::UNIX_EPOCH,
        );
        set_status(&mut frontmatter, status);
        frontmatter.links = scan_wikilinks(body)
            .into_iter()
            .map(ArtifactId::new)
            .collect();
        frontmatter
            .extra
            .insert(TITLE_KEY.to_owned(), serde_json::json!(format!("T {slug}")));
        let artifact = KnowledgeArtifact::new(
            ArtifactId::new(format!("palace/{slug}")),
            ArtifactKind::PalaceNode,
            frontmatter,
            body,
        );
        store
            .write_artifact(&store.palace_path(&ArtifactId::new(slug)), &artifact)
            .map_err(ctx("write node"))
    }

    fn json(output: ToolOutput) -> TestResult<serde_json::Value> {
        match output {
            ToolOutput::Json { content } => Ok(content),
            other => Err(TestError::Unexpected(format!(
                "expected JSON output, got {other:?}"
            ))),
        }
    }

    fn ids(value: &serde_json::Value, key: &str) -> Vec<String> {
        value[key]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["id"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Ein Speicher mit je einem Knoten pro Sichtbarkeitsfall, alle zum
    /// Stichwort „canary“; `hub` ist established und wird von allen verlinkt.
    fn seeded(label: &str) -> TestResult<Arc<KnowledgeStore>> {
        let store = temporary_store(label)?;
        write_node(
            &store,
            "hub",
            PalaceStatus::Established,
            VisibilityScope::OperatorOnly,
            "Canary Deploy Grundlagen.",
        )?;
        write_node(
            &store,
            "shared",
            PalaceStatus::Established,
            VisibilityScope::OperatorOnly,
            "Canary Rollback, siehe [[palace/hub]].",
        )?;
        write_node(
            &store,
            "draft",
            PalaceStatus::Provisional,
            VisibilityScope::OperatorOnly,
            "Canary Entwurf, siehe [[palace/hub]].",
        )?;
        write_node(
            &store,
            "retired",
            PalaceStatus::Superseded,
            VisibilityScope::OperatorOnly,
            "Canary alt, siehe [[palace/hub]].",
        )?;
        write_node(
            &store,
            "private",
            PalaceStatus::Established,
            VisibilityScope::SelfOnly,
            "Canary privat, siehe [[palace/hub]].",
        )?;
        let mut frontmatter = Frontmatter::new(
            AgentId::new("operator"),
            VisibilityScope::OperatorOnly,
            jiff::Timestamp::UNIX_EPOCH,
        );
        set_status(&mut frontmatter, PalaceStatus::Established);
        topic::write(
            &store,
            "topic-canary",
            frontmatter,
            "Canary Thema [[palace/hub]]",
        )
        .map_err(ctx("write topic"))?;
        Ok(store)
    }

    #[test]
    fn provider_lists_exactly_the_two_read_only_tools() {
        let provider =
            PalaceToolProvider::new(Arc::new(KnowledgeStore::new(std::path::Path::new("/x"))));
        let names: Vec<String> = provider
            .tools()
            .iter()
            .map(|spec| {
                let ToolSpec::Function(function) = spec;
                function.name.as_str().to_owned()
            })
            .collect();
        assert_eq!(
            names,
            vec![PALACE_SEARCH.to_owned(), PALACE_RECALL.to_owned()]
        );
        for name in PalaceToolProvider::TOOL_NAMES {
            assert!(provider.executor(&ToolName::new(*name)).is_some(), "{name}");
            assert!(provider.parallel_safe(&ToolName::new(*name)), "{name}");
        }
        assert!(
            provider
                .executor(&ToolName::new("palace.promote"))
                .is_none()
        );
        assert_eq!(
            PalaceToolProvider::TOOL_NAMES.len(),
            PalaceToolProvider::TOOL_PERMISSIONS.len()
        );
        for permission in PalaceToolProvider::TOOL_PERMISSIONS {
            assert_eq!(*permission, Some(Permission::ReadWorkspace));
        }
    }

    #[test]
    fn search_sees_only_established_shared_nodes() -> TestResult {
        let store = seeded("search")?;
        let found = json(execute_search(
            &store,
            serde_json::json!({ "query": "canary", "limit": 20 }),
        ))?;
        let mut hits = ids(&found, "hits");
        hits.sort();
        assert_eq!(hits, vec!["palace/hub", "palace/shared"], "{found}");
        assert_eq!(
            found["hits"][0]["title"]
                .as_str()
                .map(|t| t.starts_with("T ")),
            Some(true)
        );
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn recall_hops_never_reach_provisional_or_superseded_nodes() -> TestResult {
        let store = seeded("recall")?;
        // „Grundlagen“ trifft nur `hub` direkt; alle anderen verlinken `hub`
        // und wären über einen Backlink-Hop erreichbar.
        let recalled = json(execute_recall(
            &store,
            serde_json::json!({ "query": "Grundlagen", "max_hops": 2, "limit": 10 }),
        ))?;
        let nodes = ids(&recalled, "nodes");
        assert_eq!(nodes, vec!["palace/hub", "palace/shared"], "{recalled}");
        assert_eq!(recalled["nodes"][1]["via"][0], "palace/hub");
        assert_eq!(recalled["nodes"][1]["links"][0], "palace/hub");
        assert!(
            recalled["nodes"][0]["body"]
                .as_str()
                .is_some_and(|body| body.contains("Grundlagen"))
        );

        let direct = json(execute_recall(
            &store,
            serde_json::json!({ "query": "Grundlagen", "max_hops": 0 }),
        ))?;
        assert_eq!(ids(&direct, "nodes"), vec!["palace/hub"]);
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn same_title_keeps_distinct_sources_and_alias_does_not_transfer_a_property() -> TestResult {
        use harw_knowledge::memory::palace::REVISION_KEY;
        // One immutable fixture revision. B cites A as an analogue, while
        // B's possible resemblance to C exists only as a prose hint.
        let mut index = KnowledgeIndex::new();
        for (id, title, body, declared) in [
            ("palace/a", "Lumen", "Only A has property Quartz.", None),
            ("palace/b", "Lumen", "Analogue [[palace/a|Faro]]. Maybe [[palace/c|Haze]].", Some("palace/a")),
            ("palace/c", "Drift", "Speculation about [[palace/b]].", None),
        ] {
            let mut fm = Frontmatter::new(AgentId::new("reviewer"),
                VisibilityScope::OperatorOnly, jiff::Timestamp::UNIX_EPOCH);
            set_status(&mut fm, PalaceStatus::Established);
            fm.extra.insert(REVISION_KEY.to_owned(), serde_json::json!(7));
            fm.extra.insert(TITLE_KEY.to_owned(), serde_json::json!(title));
            fm.links = declared.into_iter().map(ArtifactId::new).collect();
            index.insert(KnowledgeArtifact::new(ArtifactId::new(id), ArtifactKind::PalaceNode, fm, body));
        }
        let view = visible_navigation(&index);
        let lookup = |query, hops| find_nodes(&view, query, hops, 10)
            .map(|found| found.hits).map_err(TestError::Unexpected);
        let both = lookup("Lumen", 0)?;
        let [a, b] = both.as_slice() else { return Err(TestError::Missing("two labeled nodes")); };
        assert_eq!(a["title"], b["title"]);
        assert_eq!(a["id"], "palace/a");
        assert_eq!(b["id"], "palace/b");
        assert_ne!(a["revision"], b["revision"]);
        assert_eq!(lookup("palace/a", 0)?, vec![a.clone()]);
        let resolved = lookup("alias:Faro", 0)?;
        let [alias] = resolved.as_slice() else { return Err(TestError::Missing("one alias")); };
        assert_eq!(alias["id"], a["id"]);
        assert_eq!(alias["revision"], a["revision"]);
        assert_eq!(alias["alias_source"]["id"], b["id"]);
        assert_eq!(alias["alias_source"]["revision"], b["revision"]);
        assert!(lookup("alias:Haze", 0)?.is_empty());
        assert!(lookup("palace/absent", 2)?.is_empty());
        let related = lookup("palace/a", 2)?;
        let [root, neighbor] = related.as_slice() else { return Err(TestError::Missing("one neighbor")); };
        assert_eq!(neighbor["via"], serde_json::json!(["palace/a", "palace/b"]));
        assert_eq!(neighbor["links"], serde_json::json!(["palace/a"]));
        assert_eq!(neighbor["link_revisions"][0], root["revision"]);
        assert_eq!(neighbor["revision"], b["revision"]);
        assert!(root["body"].as_str().is_some_and(|s| s.contains("Quartz")));
        assert!(!neighbor.to_string().contains("Quartz"));
        assert!(!neighbor.to_string().contains("palace/c"));
        assert!(!lookup("palace/c", 0)?.iter().any(|n| n.to_string().contains("Quartz")));
        Ok(())
    }

    #[test]
    fn navigation_drops_withdrawn_nodes_and_bounds_direct_links() -> TestResult {
        let store = temporary_store("direct-edges")?;
        let mut body = String::new();
        for i in 0..10 {
            let slug = format!("other-{i}");
            write_node(&store, &slug, PalaceStatus::Established, VisibilityScope::OperatorOnly, "target")?;
            body.push_str(&format!("[[palace/{slug}]] "));
        }
        write_node(&store, "hub", PalaceStatus::Established, VisibilityScope::OperatorOnly, &body)?;
        let query = serde_json::json!({"query":"palace/hub","max_hops":0});
        let before = json(execute_recall(&store, query.clone()))?;
        assert_eq!(before["nodes"][0]["links"].as_array().map(Vec::len), Some(8));
        assert_eq!(before["nodes"][0]["links_truncated"], true);
        assert!(!before.to_string().contains("palace/other-9"));
        write_node(&store, "other-0", PalaceStatus::Superseded, VisibilityScope::OperatorOnly, "target")?;
        let after = json(execute_recall(&store, query))?;
        assert!(!after.to_string().contains("palace/other-0"));
        assert_ne!(before["nodes"][0]["revision"], after["nodes"][0]["revision"]);
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn bounds_and_arguments_are_enforced() -> TestResult {
        let store = seeded("bounds")?;
        let is_error = |output: ToolOutput| matches!(output, ToolOutput::Error { .. });
        assert!(is_error(execute_recall(
            &store,
            serde_json::json!({ "query": "canary", "max_hops": 3 })
        )));
        assert!(is_error(execute_recall(
            &store,
            serde_json::json!({ "query": "canary", "limit": 11 })
        )));
        assert!(is_error(execute_search(
            &store,
            serde_json::json!({ "query": "canary", "limit": 0 })
        )));
        assert!(is_error(execute_search(
            &store,
            serde_json::json!({ "query": "  " })
        )));
        assert!(is_error(execute_search(
            &store,
            serde_json::json!({ "query": "canary", "scope": "all" })
        )));
        // strict-Modus: ausgelassene Felder kommen als null.
        let nulls = json(execute_recall(
            &store,
            serde_json::json!({ "query": "canary", "max_hops": null, "limit": null }),
        ))?;
        assert_eq!(nulls["max_hops"], 1);
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn output_is_capped() -> TestResult {
        let store = temporary_store("cap")?;
        let long = format!("canary {}", "x".repeat(RECALL_BODY_CHARS * 2));
        for index in 0..8 {
            write_node(
                &store,
                &format!("n{index}"),
                PalaceStatus::Established,
                VisibilityScope::OperatorOnly,
                &long,
            )?;
        }
        let recalled = json(execute_recall(
            &store,
            serde_json::json!({ "query": "canary", "limit": 10, "max_hops": 0 }),
        ))?;
        assert_eq!(recalled["truncated"], true);
        let total: usize = recalled["nodes"]
            .as_array()
            .map(|nodes| {
                nodes
                    .iter()
                    .filter_map(|node| node["body"].as_str())
                    .map(|body| body.chars().count())
                    .sum()
            })
            .unwrap_or(0);
        // Je Body höchstens RECALL_BODY_CHARS plus Auslassungszeichen.
        assert!(total <= MAX_OUTPUT_CHARS + 8, "{total}");
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn native_projection_requires_exact_own_project_and_active_store() -> TestResult {
        use crate::memory_tools::fixture::{Reads, World};
        use harw_knowledge::memory::palace::RelationReadError;
        let world = World::new()?;
        let record = world.isolate(
            "links", Reads { general: true, unknown: true, projects: true }, false,
        )?;
        let project = OriginProjectId::parse(record.id.as_str()).ok_or(TestError::Missing("id"))?;
        let own = Arc::new(KnowledgeStore::new(&PartLayout::at(world.part_dir(&record)?).knowledge)
            .with_write_origin(KnowledgeOrigin::Project(project.clone())));
        write_node(&own, "a", PalaceStatus::Established, VisibilityScope::OperatorOnly, "fixture")?;
        let id = ArtifactId::new("palace/a");
        let revision = agent_view(&own).map_err(TestError::Unexpected)?
            .get(&id).and_then(navigation_revision).ok_or(TestError::Missing("revision"))?;
        let provider = PalaceToolProvider::new(own);
        assert_eq!(provider.native_project_links(&project, &id, &revision), Err(RelationReadError::Denied));
        let provider = provider.with_project_memory(Some(world.memory("links")?));
        assert_eq!(provider.native_project_links(&project, &id, &revision), Ok(vec![]));
        let other = OriginProjectId::parse(&"b".repeat(32)).ok_or(TestError::Missing("foreign"))?;
        assert_eq!(provider.native_project_links(&other, &id, &revision), Err(RelationReadError::Denied));
        let wrong = PalaceToolProvider::new(Arc::new(world.shared_knowledge()
            .with_write_origin(KnowledgeOrigin::Project(project.clone()))))
            .with_project_memory(Some(world.memory("links")?));
        assert_eq!(wrong.native_project_links(&project, &id, &revision), Err(RelationReadError::Denied));
        Ok(())
    }

    #[test]
    fn an_isolated_project_sees_foreign_nodes_only_by_origin() -> TestResult {
        use crate::memory_tools::fixture::{Reads, World, error_of, json_of, values};
        let world = World::new()?;
        const NONE: &[&str] = &[];
        let project =
            OriginProjectId::parse(&"a".repeat(32)).ok_or(TestError::Missing("project id"))?;
        for (slug, origin) in [
            ("general", KnowledgeOrigin::General),
            ("project", KnowledgeOrigin::Project(project)),
            ("unknown", KnowledgeOrigin::Unknown),
        ] {
            write_node(
                &world.shared_knowledge().with_write_origin(origin),
                slug,
                PalaceStatus::Established,
                VisibilityScope::OperatorOnly,
                "Canary Wissen.",
            )?;
        }
        for (name, general, unknown, projects, expected) in [
            ("none", false, false, false, NONE),
            ("general", true, false, false, &["general"][..]),
            ("unknown", true, true, false, &["general", "unknown"][..]),
            ("projects", false, false, true, &["project"][..]),
            (
                "all",
                true,
                true,
                true,
                &["general", "project", "unknown"][..],
            ),
        ] {
            let reads = Reads {
                general,
                unknown,
                projects,
            };
            let record = world.isolate(name, reads, false)?;
            let part = PartLayout::at(world.part_dir(&record)?).knowledge;
            let own = KnowledgeStore::new(&part);
            write_node(
                &own,
                "own",
                PalaceStatus::Established,
                VisibilityScope::OperatorOnly,
                "Canary im Anteil.",
            )?;
            let memory = world.memory(name)?;
            for (tool, key) in [(PalaceTool::Search, "hits"), (PalaceTool::Recall, "nodes")] {
                let arguments = serde_json::json!({ "query": "canary" });
                let output = json_of(execute_in_context(
                    memory.call("s", "t"),
                    &own,
                    tool,
                    arguments.clone(),
                ))?;
                assert_eq!(ids(&output, key), ["palace/own"]);
                assert_eq!(values(&output, "foreign", "source"), expected);
                assert_eq!(output.get("foreign").is_none(), expected.is_empty());

                let wrong = error_of(execute_in_context(
                    memory.call("s", "t"),
                    &world.shared_knowledge(),
                    tool,
                    arguments,
                ))?;
                assert!(wrong.contains("gehört nicht"), "{wrong}");
            }
        }
        Ok(())
    }

    /// Neun fremde Treffer aus zwei Werkzeugen: acht kommen an, der nächste
    /// Turn beginnt neu.
    #[test]
    fn foreign_hits_share_one_turn_budget_across_tools() -> TestResult {
        use crate::memory_tools::MAX_FOREIGN_HITS;
        use crate::memory_tools::fixture::{Reads, World, json_of, values, write_fact};
        let world = World::new()?;
        let shared = world
            .shared_knowledge()
            .with_write_origin(KnowledgeOrigin::General);
        for index in 0..4 {
            write_node(
                &shared,
                &format!("n{index}"),
                PalaceStatus::Established,
                VisibilityScope::OperatorOnly,
                "Canary Wissen.",
            )?;
        }
        for index in 0..5 {
            write_fact(
                &world.shared_facts(),
                harw_memory::FactScope::Global,
                Some(harw_memory::OriginLabel::General),
                &format!("f{index}"),
                &format!("Canary {index}"),
            )?;
        }
        let reads = Reads {
            general: true,
            ..Reads::default()
        };
        let record = world.isolate("garden", reads, false)?;
        let own = KnowledgeStore::new(&PartLayout::at(world.part_dir(&record)?).knowledge);
        let memory = world.memory("garden")?;
        for turn in ["t1", "t2"] {
            let query = serde_json::json!({ "query": "canary" });
            let facts = json_of(world.recall("garden", memory.call("s", turn), query.clone())?)?;
            assert!(facts.get("foreign_notice").is_none());
            let nodes = json_of(execute_in_context(
                memory.call("s", turn),
                &own,
                PalaceTool::Search,
                query,
            ))?;
            let delivered = values(&facts, "foreign", "source").len()
                + values(&nodes, "foreign", "source").len();
            assert_eq!(delivered, MAX_FOREIGN_HITS);
            assert_eq!(nodes["foreign_truncated"], serde_json::json!(true));
            assert!(nodes["foreign_notice"].is_string());
        }
        Ok(())
    }
}
