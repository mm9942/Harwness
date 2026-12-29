//! Model schema visibility within the already admitted and callable registry.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Weak};

use harw_extension_api::ToolProvider;
use harw_protocol::ToolCallResult;
use harw_tools::discovery::{
    RESIDENT_TOOL_NAMES, TOOL_DISCOVER_NAME, ToolDiscoveryBatch, ToolDiscoveryPage,
    ToolDiscoveryQuery, ToolDiscoveryQueryPage, ToolDiscoveryResponse,
};
use harw_tools::spec::TOOL_DESCRIBE_NAME;
use harw_tools::{ToolCall, ToolExecutionContext, ToolSpec};
use harw_types::{ContentDigest, ItemId};

use super::{collect_tool_catalog, tool_enabled};
use crate::activation::ToolExposure;
use crate::{AgentSession, CoreResult};

mod name_query;
mod exploration;
pub(crate) use exploration::{ExplorerPredecessor, explorer_predecessor, record_exploration, result_revision};

const PAGE_SIZE: usize = 32;
const MAX_QUERY_BYTES: usize = 128;
const MAX_QUERIES: usize = 6;
const MAX_REVEALED_TOOLS: usize = 6;

/// A current provider entry. The projected and full specifications share one
/// validated callable contract.
#[derive(Clone)]
pub(super) struct AdmittedTool {
    pub(super) source: Arc<dyn ToolProvider>,
    pub(super) full: ToolSpec,
    pub(super) projected: Option<ToolSpec>,
}

impl AdmittedTool {
    #[cfg(test)]
    pub(super) fn new(source: Arc<dyn ToolProvider>, full: ToolSpec) -> Self {
        Self {
            source,
            full,
            projected: None,
        }
    }

    pub(super) fn model_spec(self) -> ToolSpec {
        self.projected.unwrap_or(self.full)
    }

    /// Always part of the model surface, independent of any reveal.
    fn is_resident(&self) -> bool {
        RESIDENT_TOOL_NAMES.contains(&self.full.name())
    }

    fn descriptor_digest(&self) -> Option<ContentDigest> {
        serde_json::to_vec(&self.full)
            .ok()
            .map(|bytes| ContentDigest::of(&bytes))
    }

    fn invocation(&self, session: &AgentSession) -> harw_tools::discovery::Gate {
        let ToolSpec::Function(spec) = &self.full;
        let canonical = self.source.activation_name(&spec.name).unwrap_or(self.full.name());
        session.invocation_gate(canonical)
    }

    /// Only canonical, linked Explorer descriptors may enter a model offer.
    /// Non-Explorer extension tools keep their own activation rules.
    pub(super) fn explorer_visible(&self, session: &AgentSession) -> bool {
        use harw_tools::discovery::{Binding, Gate, Requirement};
        let ToolSpec::Function(function) = &self.full;
        let name = self.full.name();
        let alias = self.source.activation_name(&function.name);
        if !name.starts_with("explore.") && !alias.is_some_and(|s| s.starts_with("explore.")) {
            return true;
        }
        let Some(check) = session.explorer_check else { return false };
        let Some(demand) = harw_tools::exploration::Demand::for_name(name) else { return false };
        alias.is_none() && self.invocation(session) == Gate::CheckAtDispatch
            && matches!(session.tool_requirement(name),
                Requirement::Required | Requirement::Optional | Requirement::Unknown)
            && crate::session::tool_binding(session.registry(), name) == Binding::Bound
            && check(&self.full, None) == Some(demand)
            && self.projected.as_ref().is_none_or(|spec| check(spec, None) == Some(demand))
    }

    fn name_digest(&self) -> ContentDigest {
        ContentDigest::of(self.full.name().as_bytes())
    }
}

struct Reveal {
    name: ContentDigest,
    descriptor: ContentDigest,
    source: Weak<dyn ToolProvider>,
    resident: bool,
}

impl Reveal {
    fn from_current(tool: &AdmittedTool) -> Option<Self> {
        if !tool.source.tool_source_is_current() {
            return None;
        }
        Some(Self {
            name: tool.name_digest(),
            descriptor: tool.descriptor_digest()?,
            source: Arc::downgrade(&tool.source),
            resident: tool.is_resident(),
        })
    }

    fn matches(&self, tool: &AdmittedTool) -> bool {
        self.name == tool.name_digest()
            && self.source.ptr_eq(&Arc::downgrade(&tool.source))
            && Some(self.descriptor) == tool.descriptor_digest()
            && tool.source.tool_source_is_current()
    }
}

/// Session-owned metadata only. Digests and weak identity retain neither
/// provider lifetimes nor the full text of retained definitions.
pub(crate) struct ProgressiveTools {
    enabled: bool,
    catalog_salt: ItemId,
    epoch: u64,
    reveals: VecDeque<Reveal>,
}

impl Default for ProgressiveTools {
    fn default() -> Self {
        Self {
            enabled: false,
            catalog_salt: ItemId::new(),
            epoch: 0,
            reveals: VecDeque::new(),
        }
    }
}

impl ProgressiveTools {
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.clear();
    }

    pub(crate) fn clear(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.reveals.clear();
    }

    #[cfg(test)]
    pub(super) fn reveal(&mut self, tool: &AdmittedTool) {
        self.reveal_all(Reveal::from_current(tool));
    }

    fn reveal_all(&mut self, reveals: impl IntoIterator<Item = Reveal>) {
        if self.enabled {
            for reveal in reveals {
                // A resident is always visible. It needs no place here and
                // must not evict a deferred tool.
                if reveal.resident {
                    continue;
                }
                self.reveals.retain(|entry| entry.name != reveal.name);
                if self.reveals.len() == MAX_REVEALED_TOOLS {
                    self.reveals.pop_front();
                }
                self.reveals.push_back(reveal);
            }
        }
    }

    pub(super) fn is_revealed(&self, tool: &AdmittedTool) -> bool {
        if self.reveals.is_empty() || !tool.source.tool_source_is_current() {
            return false;
        }
        self.reveals.iter().any(|entry| entry.matches(tool))
    }

    fn can_project(&self, catalog: &[AdmittedTool]) -> bool {
        self.enabled
            && [TOOL_DISCOVER_NAME, TOOL_DESCRIBE_NAME]
                .iter()
                .all(|required| catalog.iter().any(|tool| tool.full.name() == *required))
    }
}

/// A short-lived projection retained while request context is assembled.
pub(super) struct DiscoveryProjection {
    catalog_salt: ItemId,
    epoch: u64,
    deferred: BTreeSet<String>,
    visible: BTreeMap<String, (Arc<dyn ToolProvider>, ContentDigest)>,
}

impl DiscoveryProjection {
    pub(super) fn allows_current(&self, session: &AgentSession, spec: &ToolSpec) -> bool {
        // A mode or route can be replaced and restored with identical specs.
        // Only this visit may use its projected tools and generated handoffs.
        let current = session.progressive_tools();
        if self.catalog_salt != current.catalog_salt
            || self.epoch != current.epoch
            || self.deferred.contains(spec.name())
        {
            return false;
        }
        let Some((source, digest)) = self.visible.get(spec.name()) else {
            // Generated handoffs were composed alongside the canonical tools.
            return true;
        };
        let ToolSpec::Function(function) = spec;
        tool_enabled(session, source.as_ref(), &function.name)
            && source.tools().into_iter().any(|current| {
                current.name() == spec.name()
                    && serde_json::to_vec(&current)
                        .is_ok_and(|bytes| ContentDigest::of(&bytes) == *digest)
            })
            && source.executor(&function.name).is_some()
            && source.tool_source_is_current()
    }
}

/// Build instruction input only from the already revalidated wire surface.
/// Discovery may add callable schemas for a visit. It must not rewrite the
/// system instructions. Generated handoffs have no registered catalog entry.
pub(super) fn instruction_names<'a>(
    tools: &'a [ToolSpec],
    projection: Option<&DiscoveryProjection>,
) -> Vec<&'a str> {
    tools
        .iter()
        .map(ToolSpec::name)
        .filter(|name| {
            projection.is_none_or(|view| {
                RESIDENT_TOOL_NAMES.contains(name)
                    || (!view.visible.contains_key(*name) && !view.deferred.contains(*name))
            })
        })
        .collect()
}

/// The declared tool surface also serves delegation/remote worker rights
/// projection. Do not remove schema-only entries from that contract: a
/// remote worker can own the actual executor. The local model and its
/// discovery surface, however, may only expose registered tools that this
/// session can actually dispatch through its current source. Generated
/// delegation tools are composed separately by the turn loop.
fn collect_callable_tool_catalog(
    session: &AgentSession,
    authored_help: bool,
) -> CoreResult<Vec<AdmittedTool>> {
    let mut catalog = collect_tool_catalog(session, authored_help)?;
    catalog.retain(|tool| {
        let ToolSpec::Function(function) = &tool.full;
        use harw_tools::discovery::{Gate, Requirement};
        // An unknown extension can advertise its own schema. No such entry
        // can satisfy a required permission contract or assert a grant.
        session.tool_requirement(tool.full.name()) != Requirement::Forbidden
            && matches!(tool.invocation(session), Gate::CheckAtDispatch | Gate::Unknown)
            && tool.source.executor(&function.name).is_some()
            && tool.source.tool_source_is_current()
            && tool.explorer_visible(session)
    });
    Ok(catalog)
}

/// All admitted specs for the workflow compiler, plus names to defer only
/// when emitting the provider-bound array. Generated handoffs then remain
/// resident since they are composed after this registered catalog.
pub(super) fn prepare_model_catalog(
    session: &AgentSession,
) -> CoreResult<(Vec<ToolSpec>, Option<DiscoveryProjection>, ContentDigest)> {
    let catalog = collect_callable_tool_catalog(session, session.compact_tool_schemas())?;
    for name in session.required_tools() {
        let binding = crate::session::tool_binding(session.registry(), name);
        if binding == harw_tools::discovery::Binding::GeneratedPending {
            // Checked in assemble_round_request after the actual spawner projection.
            continue;
        }
        if !catalog.iter().any(|tool| tool.full.name() == name
            && tool.invocation(session) == harw_tools::discovery::Gate::CheckAtDispatch)
            || binding != harw_tools::discovery::Binding::Bound
        {
            return Err(crate::CoreError::TurnRejected(format!(
                "required tool {name} has no current callable binding"
            )));
        }
    }
    let revision = registered_revision(session, &catalog)
        .ok_or_else(|| crate::CoreError::TurnRejected("stale registered tool surface".into()))?;
    let state = session.progressive_tools();
    if !state.can_project(&catalog) {
        return Ok((
            catalog.into_iter().map(AdmittedTool::model_spec).collect(),
            None, revision,
        ));
    }

    let mut projection = DiscoveryProjection {
        catalog_salt: state.catalog_salt.clone(),
        epoch: state.epoch,
        deferred: BTreeSet::new(),
        visible: BTreeMap::new(),
    };
    let mut tools = Vec::with_capacity(catalog.len());
    for tool in catalog {
        // A resident keeps the same spec for the whole visit, so the provider
        // prompt cache stays valid. Its full help is in the discovery result.
        let resident = tool.is_resident();
        let revealed = !resident && state.is_revealed(&tool);
        let tier = if resident || revealed {
            ToolExposure::Resident
        } else {
            ToolExposure::Deferred
        };
        if tier == ToolExposure::Resident
            && let Some(digest) = tool.descriptor_digest()
        {
            projection.visible.insert(
                tool.full.name().to_owned(),
                (Arc::clone(&tool.source), digest),
            );
        } else {
            projection.deferred.insert(tool.full.name().to_owned());
        }
        tools.push(if revealed {
            tool.full
        } else {
            tool.model_spec()
        });
    }
    Ok((tools, Some(projection), revision))
}

/// The exact source/catalog consumed by a discovery operation.
pub(super) struct DiscoveryReceipt {
    catalog_revision: ContentDigest,
    reveals: Vec<Reveal>,
}

/// Attach metadata to the two discovery operations only. The optional receipt
/// lets the dispatcher recheck the result before exposing it or selecting it.
pub(super) fn prepare_tool_discovery(
    session: &AgentSession,
    context: ToolExecutionContext,
    call: &ToolCall,
) -> (ToolExecutionContext, Option<DiscoveryReceipt>) {
    if call.name.as_str() == TOOL_DESCRIBE_NAME {
        let Some(name) = call
            .arguments
            .get("name")
            .and_then(serde_json::Value::as_str)
        else {
            return (context, None);
        };
        // A description can finish after the current mode or provider was
        // replaced and restored. A matching name and schema alone cannot
        // make that previous visit current again.
        if let Ok(tools) = collect_callable_tool_catalog(session, false)
            && let Some(revision) = catalog_revision(session, &tools)
            && let Some(tool) = tools.into_iter().find(|tool| tool.full.name() == name)
            && let Some(reveal) = Reveal::from_current(&tool)
        {
            return (
                context.with_described_tool(tool.full),
                Some(DiscoveryReceipt {
                    catalog_revision: revision,
                    reveals: vec![reveal],
                }),
            );
        }
        return (context, None);
    }

    if call.name.as_str() == TOOL_DISCOVER_NAME
        && let Ok(query) = serde_json::from_value::<ToolDiscoveryQuery>(call.arguments.clone())
        && let Ok(catalog) = collect_callable_tool_catalog(session, false)
    {
        let (response, receipt) = page(session, catalog, query);
        return (context.with_tool_discovery(response), receipt);
    }
    (context, None)
}

pub(super) fn finish_tool_discovery(
    session: &mut AgentSession,
    receipt: Option<DiscoveryReceipt>,
    result: &mut ToolCallResult,
) {
    let Some(receipt) = receipt.filter(|_| result.is_success()) else {
        return;
    };
    let valid = collect_callable_tool_catalog(session, false).is_ok_and(|current| {
        catalog_revision(session, &current) == Some(receipt.catalog_revision)
            && receipt
                .reveals
                .iter()
                .all(|reveal| current.iter().any(|tool| reveal.matches(tool)))
    });
    if valid {
        session.progressive_tools_mut().reveal_all(receipt.reveals);
    } else {
        *result = ToolCallResult::error(
            "Tool catalog changed. Restart discovery without a cursor.".to_owned(),
        );
    }
}

fn catalog_revision(session: &AgentSession, catalog: &[AdmittedTool]) -> Option<ContentDigest> {
    let mut revision = format!(
        "harw.tool.discover.v2:{}:{}:{:?}:{}\n",
        session.progressive_tools().catalog_salt,
        session.id(),
        session.current_turn(),
        session.progressive_tools().epoch,
    )
    .into_bytes();
    // Only the salted revision leaves this function. Do not copy workspace
    // names, approval actors, command arguments or sandbox paths to discovery.
    let scope = session.spawn_context().map(|spawn| (
        spawn.organizational_role,
        spawn.sandbox.permissions().iter().collect::<Vec<_>>(),
    ));
    let policy = serde_json::to_vec(&(
        session.executable_snapshot_id().map(ToString::to_string),
        session.mode(), scope, session.default_turn_limits().map(|l| l.max_tool_calls),
    )).ok()?;
    revision.extend_from_slice(ContentDigest::of(&policy).as_bytes());
    let ceiling = session.delegable();
    for tool in catalog {
        if !tool.source.tool_source_is_current() {
            return None;
        }
        let ToolSpec::Function(function) = &tool.full;
        let alias = tool.source.activation_name(&function.name);
        let gates = serde_json::to_vec(&(
            alias, session.tool_requirement(tool.full.name()), tool.invocation(session),
            session.pass_on_tools().contains(tool.full.name()),
            session.delegation_gate(&function.name, alias.is_some(), &ceiling),
        )).ok()?;
        revision.extend_from_slice(ContentDigest::of(&gates).as_bytes());
        revision.extend_from_slice(tool.descriptor_digest()?.as_bytes());
        // The cursor is local to this session instance. A provider replacement
        // with otherwise identical tool help changes the current lease.
        let source_id = Arc::as_ptr(&tool.source) as *const () as usize;
        revision.extend_from_slice(&source_id.to_le_bytes());
    }
    Some(ContentDigest::of(&revision))
}

/// Bind the wire projection separately. A successful reveal may change the
/// next request without invalidating the cursor of the current search.
fn registered_revision(session: &AgentSession, catalog: &[AdmittedTool]) -> Option<ContentDigest> {
    let base = catalog_revision(session, catalog)?;
    let mut revision = base.as_bytes().to_vec();
    let state = session.progressive_tools();
    let progressive = state.can_project(catalog);
    for tool in catalog {
        let revealed = progressive && !tool.is_resident() && state.is_revealed(tool);
        let visible = !progressive || tool.is_resident() || revealed;
        revision.push(u8::from(visible));
        if visible {
            let wire = if revealed { &tool.full } else { tool.projected.as_ref().unwrap_or(&tool.full) };
            revision.extend_from_slice(ContentDigest::of(&serde_json::to_vec(wire).ok()?).as_bytes());
        }
    }
    Some(ContentDigest::of(&revision))
}

fn capability(
    session: &AgentSession,
    catalog: &[AdmittedTool],
    revision: ContentDigest,
    spec: &ToolSpec,
) -> Option<harw_tools::discovery::Capability> {
    use harw_tools::discovery::{Binding, Capability, Gate, Observation, Requirement, execution_owner_missing};
    let name = spec.name();
    let tool = catalog.iter().find(|tool| tool.full.name() == name)?;
    let ToolSpec::Function(function) = &tool.full;
    let requirement = session.tool_requirement(name);
    if requirement == Requirement::Forbidden || !tool.source.tool_source_is_current()
        || tool.source.executor(&function.name).is_none()
    {
        return None;
    }
    let binding = crate::session::tool_binding(session.registry(), name);
    let missing = execution_owner_missing(name);
    if missing || binding != Binding::Bound {
        return None;
    }
    let alias = tool.source.activation_name(&function.name);
    let delegate_execution = session.delegation_gate(&function.name, alias.is_some(), &session.delegable());
    let invocation = tool.invocation(session);
    if !matches!(invocation, Gate::CheckAtDispatch | Gate::Unknown) {
        return None;
    }
    Some(Capability {
        schema: "harw.agent.tool/v1",
        name: name.to_owned(),
        agent_snapshot: session.executable_snapshot_id().map(ToString::to_string),
        catalog_revision: revision.to_string(),
        descriptor_digest: tool.descriptor_digest()?.to_string(),
        requirement,
        binding,
        invocation,
        explicit_pass: session.pass_on_tools().contains(name),
        delegate_execution,
        appoint_supervisor: Gate::ExactAssignmentRequired,
        issue_derived: Gate::MissingOwner,
        distribute_derived: Gate::MissingOwner,
        outcome: Observation::InventoryOnly,
        exploration: if invocation == Gate::CheckAtDispatch && alias.is_none()
            && requirement != Requirement::Undeclared
        {
            session.explorer_check.and_then(|check| check(&tool.full, None))
        } else {
            None
        },
    })
}

fn page(
    session: &AgentSession,
    catalog: Vec<AdmittedTool>,
    request: ToolDiscoveryQuery,
) -> (ToolDiscoveryResponse, Option<DiscoveryReceipt>) {
    let ToolDiscoveryQuery {
        query,
        queries,
        cursor,
        include_descriptions,
    } = request;
    let batch = queries.is_some();
    let queries = match queries {
        Some(queries) => {
            if query.is_some()
                || cursor.is_some()
                || !(1..=MAX_QUERIES).contains(&queries.len())
                || queries
                    .iter()
                    .any(|query| query.len() > MAX_QUERY_BYTES || query.trim().is_empty())
            {
                return (ToolDiscoveryResponse::InvalidQuery, None);
            }
            queries
        }
        None => {
            let query = query.unwrap_or_default();
            if query.len() > MAX_QUERY_BYTES {
                return (ToolDiscoveryResponse::InvalidQuery, None);
            }
            vec![query]
        }
    };
    let Some(revision) = catalog_revision(session, &catalog) else {
        return (ToolDiscoveryResponse::Unavailable, None);
    };
    let Some(mut pages) = queries
        .iter()
        .map(|query| search_page(&catalog, revision, query, cursor.as_deref()))
        .collect::<Option<Vec<_>>>()
    else {
        return (ToolDiscoveryResponse::StaleCursor, None);
    };
    let (described_tools, reveals) = if include_descriptions.unwrap_or(true) {
        let Some(descriptions) = describe_matches(&pages) else {
            return (ToolDiscoveryResponse::Unavailable, None);
        };
        descriptions
    } else {
        (Vec::new(), Vec::new())
    };

    let Some(capabilities) = described_tools.iter()
        .map(|spec| capability(session, &catalog, revision, spec))
        .collect::<Option<Vec<_>>>()
    else {
        return (ToolDiscoveryResponse::Unavailable, None);
    };
    let response = if batch {
        let results = queries
            .into_iter()
            .zip(pages)
            .map(|(query, page)| ToolDiscoveryQueryPage {
                query,
                tools: page.names(),
                next_cursor: page.next_cursor,
            })
            .collect();
        ToolDiscoveryResponse::Batch(ToolDiscoveryBatch {
            results,
            described_tools,
            capabilities,
        })
    } else if let Some(page) = pages.pop() {
        ToolDiscoveryResponse::Page(ToolDiscoveryPage {
            tools: page.names(),
            next_cursor: page.next_cursor,
            described_tools,
            capabilities,
        })
    } else {
        return (ToolDiscoveryResponse::Unavailable, None);
    };
    (
        response,
        Some(DiscoveryReceipt {
            catalog_revision: revision,
            reveals,
        }),
    )
}

struct SearchPage<'a> {
    tools: Vec<&'a AdmittedTool>,
    next_cursor: Option<String>,
}

impl SearchPage<'_> {
    fn names(&self) -> Vec<String> {
        self.tools
            .iter()
            .map(|tool| tool.full.name().to_owned())
            .collect()
    }
}

fn search_page<'a>(
    catalog: &'a [AdmittedTool],
    revision: ContentDigest,
    query: &str,
    cursor: Option<&str>,
) -> Option<SearchPage<'a>> {
    let query = query.trim().to_ascii_lowercase();
    let cursor_digest = ContentDigest::of(format!("{revision}:{query}").as_bytes()).to_string();
    let offset = match cursor {
        None => 0,
        Some(cursor) => {
            let (token, offset) = cursor.split_once(':')?;
            if cursor.len() > 96 || token != cursor_digest {
                return None;
            }
            offset.parse::<usize>().ok()?
        }
    };
    let mut matches = catalog
        .iter()
        .filter(|tool| name_query::matches(tool.full.name(), &query))
        .skip(offset);
    let tools: Vec<_> = matches.by_ref().take(PAGE_SIZE).collect();
    let next_cursor = matches
        .next()
        .map(|_| format!("{cursor_digest}:{}", offset + tools.len()));
    Some(SearchPage { tools, next_cursor })
}

fn describe_matches(pages: &[SearchPage<'_>]) -> Option<(Vec<ToolSpec>, Vec<Reveal>)> {
    let mut names = BTreeSet::new();
    let mut candidates = Vec::new();
    // Give each query a chance at the shared schema budget before continuing
    // down a broad page of matches.
    for index in 0..PAGE_SIZE {
        for tool in pages
            .iter()
            .filter_map(|page| page.tools.get(index).copied())
        {
            if names.insert(tool.full.name()) {
                candidates.push(tool);
            }
        }
    }

    // Residents are visible without a reveal. They use only the part of the
    // budget that deferred matches leave free.
    let mut deferred_places = candidates
        .iter()
        .filter(|tool| !tool.is_resident())
        .count()
        .min(MAX_REVEALED_TOOLS);
    let mut resident_places = MAX_REVEALED_TOOLS - deferred_places;
    let mut descriptions = Vec::new();
    let mut reveals = Vec::new();
    for tool in candidates {
        let places = if tool.is_resident() {
            &mut resident_places
        } else {
            &mut deferred_places
        };
        if *places == 0 {
            continue;
        }
        *places -= 1;
        reveals.push(Reveal::from_current(tool)?);
        descriptions.push(tool.full.clone());
    }
    Some((descriptions, reveals))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activation::{SessionActivation, ToolProfile};
    use crate::test_support::{TestError, TestResult};
    use harw_extension_api::ExtensionRegistryBuilder;
    use harw_tools::{
        FunctionToolSpec, JsonSchema, ToolExecutor, ToolExecutorFuture, ToolName, ToolOutput,
    };
    use harw_types::AgentRole;

    const DEFERRED: [&str; 6] = [
        "mcp.fixture.lookup0",
        "mcp.fixture.lookup1",
        "mcp.fixture.lookup2",
        "mcp.fixture.lookup3",
        "mcp.fixture.lookup4",
        "mcp.fixture.lookup5",
    ];

    /// Offers a shorter authored description for each of its tools.
    struct Fixture {
        specs: Vec<ToolSpec>,
        unavailable: Option<&'static str>,
    }

    struct FixtureExecutor;

    impl ToolExecutor for FixtureExecutor {
        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolExecutionContext,
            _call: &'a ToolCall,
        ) -> ToolExecutorFuture<'a> {
            Box::pin(async {
                Ok(ToolOutput::Text {
                    content: "ok".to_owned(),
                })
            })
        }
    }

    impl ToolProvider for Fixture {
        fn tools(&self) -> Vec<ToolSpec> {
            self.specs.clone()
        }

        fn model_tool_spec(&self, name: &ToolName) -> Option<ToolSpec> {
            let mut spec = self
                .specs
                .iter()
                .find(|spec| spec.name() == name.as_str())
                .cloned()?;
            let ToolSpec::Function(function) = &mut spec;
            function.description = "Short help.".to_owned();
            Some(spec)
        }

        fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
            (self.unavailable != Some(name.as_str())
                && self.specs.iter().any(|spec| spec.name() == name.as_str()))
            .then(|| Arc::new(FixtureExecutor) as Arc<dyn ToolExecutor>)
        }
    }

    fn full_spec(name: &str) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: ToolName::new(name),
            description: format!("Complete help for {name} with every condition of its use."),
            parameters: JsonSchema::default(),
            strict: false,
        })
    }

    fn fixture_session() -> AgentSession {
        fixture_session_with_unavailable(None)
    }

    fn fixture_session_with_unavailable(unavailable: Option<&'static str>) -> AgentSession {
        let provider = Arc::new(Fixture {
            specs: RESIDENT_TOOL_NAMES
                .iter()
                .chain(&DEFERRED)
                .map(|name| full_spec(name))
                .collect(),
            unavailable,
        });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let registry = ExtensionRegistryBuilder::default()
            .tool_provider(provider)
            .build();
        let mut session = AgentSession::new(AgentRole::Assistant, None, registry, tx)
            .with_activation(SessionActivation::new(ToolProfile::Full));
        session.set_compact_tool_schemas(true);
        session.set_progressive_tool_metadata(true);
        session
    }

    fn describe(
        session: &AgentSession,
        arguments: serde_json::Value,
    ) -> TestResult<(Vec<ToolSpec>, Option<DiscoveryReceipt>)> {
        let query = serde_json::from_value::<ToolDiscoveryQuery>(arguments)?;
        let catalog = collect_callable_tool_catalog(session, false)?;
        let (response, receipt) = page(session, catalog, query);
        let described = match response {
            ToolDiscoveryResponse::Page(page) => page.described_tools,
            ToolDiscoveryResponse::Batch(batch) => batch.described_tools,
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        };
        Ok((described, receipt))
    }

    fn discover(
        session: &mut AgentSession,
        arguments: serde_json::Value,
    ) -> TestResult<Vec<ToolSpec>> {
        let (described, receipt) = describe(session, arguments)?;
        assert!(receipt.is_some());
        let mut result = ToolCallResult::success(serde_json::json!({}));
        finish_tool_discovery(session, receipt, &mut result);
        assert!(result.is_success());
        Ok(described)
    }

    fn visible(session: &AgentSession) -> TestResult<Vec<ToolSpec>> {
        let (tools, projection, _) = prepare_model_catalog(session)?;
        let projection = projection.ok_or(TestError::Missing("discovery projection"))?;
        Ok(tools
            .into_iter()
            .filter(|spec| projection.allows_current(session, spec))
            .collect())
    }

    fn select(specs: Vec<ToolSpec>, names: &[&str]) -> Vec<ToolSpec> {
        specs
            .into_iter()
            .filter(|spec| names.contains(&spec.name()))
            .collect()
    }

    fn full_specs(names: &[&str]) -> Vec<ToolSpec> {
        names.iter().map(|name| full_spec(name)).collect()
    }

    #[test]
    fn resident_specs_stay_byte_identical_after_discovery() -> TestResult {
        let mut session = fixture_session();
        let before = visible(&session)?;
        assert_eq!(
            before.iter().map(ToolSpec::name).collect::<BTreeSet<_>>(),
            RESIDENT_TOOL_NAMES.iter().copied().collect::<BTreeSet<_>>()
        );
        assert!(before.iter().all(|spec| *spec != full_spec(spec.name())));
        let before = serde_json::to_vec(&before)?;

        let described = discover(
            &mut session,
            serde_json::json!({"queries": RESIDENT_TOOL_NAMES}),
        )?;
        assert_eq!(described, full_specs(RESIDENT_TOOL_NAMES));
        assert_eq!(serde_json::to_vec(&visible(&session)?)?, before);

        discover(&mut session, serde_json::json!({"query": DEFERRED[0]}))?;
        let after = visible(&session)?;
        let revealed = select(after.clone(), &DEFERRED);
        assert_eq!(revealed, full_specs(&DEFERRED[..1]));
        assert_eq!(
            serde_json::to_vec(&select(after, RESIDENT_TOOL_NAMES))?,
            before
        );
        Ok(())
    }

    #[test]
    fn reveal_changes_callability_without_rewriting_instruction_inputs() -> TestResult {
        let mut session = fixture_session();
        let before = visible(&session)?;
        let (_, _, earlier) = prepare_model_catalog(&session)?;
        let cursor = catalog_revision(&session, &collect_callable_tool_catalog(&session, false)?);
        discover(&mut session, serde_json::json!({"query": DEFERRED[0]}))?;
        let (mut tools, view, current) = prepare_model_catalog(&session)?;
        assert_ne!(earlier, current);
        assert!(cursor.is_some());
        assert_eq!(cursor, catalog_revision(&session, &collect_callable_tool_catalog(&session, false)?));
        let view = view.ok_or(TestError::Missing("discovery projection"))?;
        tools.push(full_spec("transfer_to_fixture"));
        tools.retain(|spec| view.allows_current(&session, spec));
        assert!(instruction_names(&tools, None).contains(&DEFERRED[0]));
        let mut expected = instruction_names(&before, None);
        expected.push("transfer_to_fixture");
        assert_eq!(instruction_names(&tools, Some(&view)), expected);

        session.set_progressive_tool_metadata(false);
        tools.retain(|spec| view.allows_current(&session, spec));
        assert!(instruction_names(&tools, Some(&view)).is_empty());
        Ok(())
    }

    #[test]
    fn discovered_residents_do_not_evict_revealed_tools() -> TestResult {
        let mut session = fixture_session();
        discover(&mut session, serde_json::json!({"query": "mcp.fixture."}))?;
        let revealed = select(visible(&session)?, &DEFERRED);
        assert_eq!(revealed, full_specs(&DEFERRED));

        discover(
            &mut session,
            serde_json::json!({"queries": RESIDENT_TOOL_NAMES}),
        )?;
        let revealed = select(visible(&session)?, &DEFERRED);
        assert_eq!(revealed, full_specs(&DEFERRED));
        Ok(())
    }

    #[test]
    fn broad_discovery_describes_deferred_tools_before_residents() -> TestResult {
        let mut session = fixture_session();
        let described = discover(&mut session, serde_json::json!({"query": ""}))?;
        assert_eq!(described, full_specs(&DEFERRED));
        let revealed = select(visible(&session)?, &DEFERRED);
        assert_eq!(revealed, full_specs(&DEFERRED));
        Ok(())
    }

    #[test]
    fn discovery_and_model_catalog_exclude_registered_tools_without_executor() -> TestResult {
        let mut session = fixture_session_with_unavailable(Some(DEFERRED[0]));
        let (tools, _, _) = prepare_model_catalog(&session)?;
        assert!(!tools.iter().any(|spec| spec.name() == DEFERRED[0]));
        assert!(tools.iter().any(|spec| spec.name() == DEFERRED[1]));
        // A declared descriptor still belongs to the rights surface; only
        // this local model/discovery projection excludes the missing executor.
        assert!(
            super::super::collect_tools(&session)?
                .iter()
                .any(|spec| spec.name() == DEFERRED[0])
        );
        let discovered = discover(&mut session, serde_json::json!({"query": "mcp_fixture"}))?;
        assert!(!discovered.iter().any(|spec| spec.name() == DEFERRED[0]));
        assert!(discovered.iter().any(|spec| spec.name() == DEFERRED[1]));
        assert!(super::super::find_executor(&session, &ToolName::new(DEFERRED[0])).is_none());
        assert!(
            super::super::find_executor(&session, &ToolName::new("mcp_fixture_lookup1")).is_none()
        );
        Ok(())
    }

    #[test]
    fn resident_receipt_still_expires() -> TestResult {
        let mut session = fixture_session();
        let (described, receipt) =
            describe(&session, serde_json::json!({"query": TOOL_DISCOVER_NAME}))?;
        assert_eq!(described, full_specs(&[TOOL_DISCOVER_NAME]));
        assert!(receipt.is_some());
        session.set_mode(crate::mode::InteractionMode::Plan);
        session.set_mode(crate::mode::InteractionMode::Chat);

        let mut result = ToolCallResult::success(serde_json::json!({}));
        finish_tool_discovery(&mut session, receipt, &mut result);
        assert!(!result.is_success());
        Ok(())
    }
}
