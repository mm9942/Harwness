//! Model schema visibility within the already admitted and callable registry.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Weak};

use harw_extension_api::ToolProvider;
use harw_protocol::ToolCallResult;
use harw_tools::discovery::{
    TOOL_DISCOVER_NAME, ToolDiscoveryPage, ToolDiscoveryQuery, ToolDiscoveryResponse,
};
use harw_tools::spec::TOOL_DESCRIBE_NAME;
use harw_tools::{CONTEXT_LOAD_TOOL_NAME, ToolCall, ToolExecutionContext, ToolSpec};
use harw_types::{ContentDigest, ItemId};

use super::{collect_tool_catalog, tool_enabled};
use crate::activation::ToolExposure;
use crate::{AgentSession, CoreResult};

const PAGE_SIZE: usize = 32;
const MAX_QUERY_BYTES: usize = 128;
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

    pub(super) fn reveal(&mut self, tool: &AdmittedTool) {
        if !self.enabled || !tool.source.tool_source_is_current() {
            return;
        }
        let Some(descriptor) = tool.descriptor_digest() else {
            return;
        };
        let name = tool.name_digest();
        self.reveals.retain(|entry| entry.name != name);
        if self.reveals.len() == MAX_REVEALED_TOOLS {
            self.reveals.pop_front();
        }
        self.reveals.push_back(Reveal {
            name,
            descriptor,
            source: Arc::downgrade(&tool.source),
        });
    }

    pub(super) fn is_revealed(&self, tool: &AdmittedTool) -> bool {
        if self.reveals.is_empty() || !tool.source.tool_source_is_current() {
            return false;
        }
        let name = tool.name_digest();
        self.reveals.iter().any(|entry| {
            entry.name == name
                && entry.source.ptr_eq(&Arc::downgrade(&tool.source))
                && Some(entry.descriptor) == tool.descriptor_digest()
        })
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
    deferred: BTreeSet<String>,
    visible: BTreeMap<String, (Arc<dyn ToolProvider>, ContentDigest)>,
}

impl DiscoveryProjection {
    pub(super) fn allows_current(&self, session: &AgentSession, spec: &ToolSpec) -> bool {
        if self.deferred.contains(spec.name()) {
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
pub(super) enum DiscoveryReceipt {
    Description(AdmittedTool),
    Page(ContentDigest),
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
        let tool = collect_tool_catalog(session, false).ok().and_then(|tools| {
            tools
                .into_iter()
                .find(|tool| tool.full.name() == name && tool.source.tool_source_is_current())
        });
        return match tool {
            Some(tool) => (
                context.with_described_tool(tool.full.clone()),
                Some(DiscoveryReceipt::Description(tool)),
            ),
            None => (context, None),
        };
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
    let current = collect_tool_catalog(session, false);
    let valid = match receipt {
        DiscoveryReceipt::Description(original) => {
            let current = current.ok().and_then(|tools| {
                tools.into_iter().find(|tool| {
                    Arc::ptr_eq(&original.source, &tool.source)
                        && tool.full == original.full
                        && tool.source.tool_source_is_current()
                })
            });
            if let Some(current) = current {
                session.progressive_tools_mut().reveal(&current);
                true
            } else {
                false
            }
        }
        DiscoveryReceipt::Page(original) => {
            current
                .ok()
                .and_then(|tools| catalog_revision(session, &tools))
                == Some(original)
        }
    };
    if !valid {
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
    mut catalog: Vec<AdmittedTool>,
    request: ToolDiscoveryQuery,
) -> (ToolDiscoveryResponse, Option<DiscoveryReceipt>) {
    let query = request.query.as_deref().unwrap_or("");
    if query.len() > MAX_QUERY_BYTES {
        return (ToolDiscoveryResponse::InvalidQuery, None);
    }
    if request
        .cursor
        .as_ref()
        .is_some_and(|cursor| cursor.len() > 96)
    {
        return (ToolDiscoveryResponse::StaleCursor, None);
    }
    let query = query.trim().to_ascii_lowercase();

    catalog.retain(|tool| tool.source.tool_source_is_current());
    let Some(revision) = catalog_revision(session, &catalog) else {
        return (ToolDiscoveryResponse::Unavailable, None);
    };
    let cursor_digest = ContentDigest::of(format!("{revision}:{query}").as_bytes()).to_string();
    let offset = match request.cursor {
        None => 0,
        Some(cursor) => {
            let Some((token, offset)) = cursor.split_once(':') else {
                return (ToolDiscoveryResponse::StaleCursor, None);
            };
            if token != cursor_digest {
                return (ToolDiscoveryResponse::StaleCursor, None);
            }
            let Ok(offset) = offset.parse::<usize>() else {
                return (ToolDiscoveryResponse::StaleCursor, None);
            };
            offset
        }
    };
    let mut matches = catalog
        .into_iter()
        .filter(|tool| tool.full.name().to_ascii_lowercase().contains(&query))
        .skip(offset);
    let tools: Vec<String> = matches
        .by_ref()
        .take(PAGE_SIZE)
        .map(|tool| tool.full.name().to_owned())
        .collect();
    let next_cursor = matches
        .next()
        .map(|_| format!("{cursor_digest}:{}", offset + tools.len()));
    (
        ToolDiscoveryResponse::Page(ToolDiscoveryPage { tools, next_cursor }),
        Some(DiscoveryReceipt::Page(revision)),
    )
}
