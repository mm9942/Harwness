//! Model schema visibility within the already admitted and callable registry.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Weak};

use harw_extension_api::ToolProvider;
use harw_protocol::ToolCallResult;
use harw_tools::discovery::{
    TOOL_DISCOVER_NAME, ToolDiscoveryBatch, ToolDiscoveryPage, ToolDiscoveryQuery,
    ToolDiscoveryQueryPage, ToolDiscoveryResponse,
};
use harw_tools::spec::TOOL_DESCRIBE_NAME;
use harw_tools::{CONTEXT_LOAD_TOOL_NAME, ToolCall, ToolExecutionContext, ToolSpec};
use harw_types::{ContentDigest, ItemId};

use super::{collect_tool_catalog, tool_enabled};
use crate::activation::ToolExposure;
use crate::{AgentSession, CoreResult};

const PAGE_SIZE: usize = 32;
const MAX_QUERY_BYTES: usize = 128;
const MAX_QUERIES: usize = 6;
const MAX_REVEALED_TOOLS: usize = 6;
const RESIDENT: &[&str] = &[
    TOOL_DISCOVER_NAME,
    TOOL_DESCRIBE_NAME,
    CONTEXT_LOAD_TOOL_NAME,
    "ask_user",
];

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

    fn descriptor_digest(&self) -> Option<ContentDigest> {
        serde_json::to_vec(&self.full)
            .ok()
            .map(|bytes| ContentDigest::of(&bytes))
    }

    fn name_digest(&self) -> ContentDigest {
        ContentDigest::of(self.full.name().as_bytes())
    }
}

struct Reveal {
    name: ContentDigest,
    descriptor: ContentDigest,
    source: Weak<dyn ToolProvider>,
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
            && source.tool_source_is_current()
    }
}

/// All admitted specs for the workflow compiler, plus names to defer only
/// when emitting the provider-bound array. Generated handoffs then remain
/// resident since they are composed after this registered catalog.
pub(super) fn prepare_model_catalog(
    session: &AgentSession,
) -> CoreResult<(Vec<ToolSpec>, Option<DiscoveryProjection>)> {
    let catalog = collect_tool_catalog(session, session.compact_tool_schemas())?;
    let state = session.progressive_tools();
    if !state.can_project(&catalog) {
        return Ok((
            catalog.into_iter().map(AdmittedTool::model_spec).collect(),
            None,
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
        let revealed = state.is_revealed(&tool);
        let tier = if revealed || RESIDENT.contains(&tool.full.name()) {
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
    Ok((tools, Some(projection)))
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
        if let Ok(tools) = collect_tool_catalog(session, false)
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
        && let Ok(catalog) = collect_tool_catalog(session, false)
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
    let valid = collect_tool_catalog(session, false).is_ok_and(|current| {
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
        "harw.tool.discover.v1:{}:{}:{:?}:{}\n",
        session.progressive_tools().catalog_salt,
        session.id(),
        session.current_turn(),
        session.progressive_tools().epoch,
    )
    .into_bytes();
    for tool in catalog {
        if !tool.source.tool_source_is_current() {
            return None;
        }
        revision.extend_from_slice(tool.descriptor_digest()?.as_bytes());
        // The cursor is local to this session instance. A provider replacement
        // with otherwise identical tool help changes the current lease.
        let source_id = Arc::as_ptr(&tool.source) as *const () as usize;
        revision.extend_from_slice(&source_id.to_le_bytes());
    }
    Some(ContentDigest::of(&revision))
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
        })
    } else if let Some(page) = pages.pop() {
        ToolDiscoveryResponse::Page(ToolDiscoveryPage {
            tools: page.names(),
            next_cursor: page.next_cursor,
            described_tools,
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
        .filter(|tool| tool.full.name().to_ascii_lowercase().contains(&query))
        .skip(offset);
    let tools: Vec<_> = matches.by_ref().take(PAGE_SIZE).collect();
    let next_cursor = matches
        .next()
        .map(|_| format!("{cursor_digest}:{}", offset + tools.len()));
    Some(SearchPage { tools, next_cursor })
}

fn describe_matches(pages: &[SearchPage<'_>]) -> Option<(Vec<ToolSpec>, Vec<Reveal>)> {
    let mut names = BTreeSet::new();
    let mut descriptions = Vec::new();
    let mut reveals = Vec::new();
    // Give each query a chance at the shared schema budget before continuing
    // down a broad page of matches.
    for index in 0..PAGE_SIZE {
        for tool in pages.iter().filter_map(|page| page.tools.get(index)) {
            if names.insert(tool.full.name()) {
                reveals.push(Reveal::from_current(tool)?);
                descriptions.push(tool.full.clone());
                if reveals.len() == MAX_REVEALED_TOOLS {
                    return Some((descriptions, reveals));
                }
            }
        }
    }
    Some((descriptions, reveals))
}
