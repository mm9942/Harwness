//! Point-in-time snapshot of the running agent tree, plus the pure helpers
//! needed to build, validate and display it.
//!
//! The snapshot is a flat, bounded, user-safe list of nodes in pre-order
//! (parents always before their children). It carries topology and short
//! status text only, never a child's private history. Producers fill it from a
//! non-blocking read of live state; consumers (tools, TUI, channel adapters)
//! render it.
//!
//! [`AgentGraph`] wraps the snapshot of one session for `agents.graph`: with a
//! revision, the agents whose parent is unknown and the jobs of the session.
//!
//! This module has no I/O, no clocks and no runtime dependencies.
//!
//! # Activity invariant
//!
//! A parent may only be [`AgentActivity::WaitingOnChildren`] when its own turn
//! has ended and every live (non-terminal) child is itself
//! `WaitingOnChildren` or running detached in the background. If any
//! foreground child is still working, the parent is not "waiting": somebody in
//! its subtree is actively working. [`derive_activity`] computes this bottom-up.

use std::collections::{HashMap, HashSet};
use std::fmt;

use harw_types::SessionId;
use serde::{Deserialize, Serialize};

use crate::session_wire::{JobRow, MAX_OVERVIEW_ROWS};

/// Current schema version of [`AgentTreeSnapshot`].
pub const AGENT_TREE_SCHEMA: u32 = 1;

/// Maximum number of characters kept in free-text fields (`task`,
/// `last_milestone`, failure `reason`). Longer text is cut on a char boundary
/// and ends with `…` (the ellipsis counts towards the cap).
pub const MAX_TEXT_CHARS: usize = 200;

/// Maximum characters of the milestone shown on one rendered tree line.
pub const RENDER_MILESTONE_CHARS: usize = 60;

/// Number of leading characters of an id shown in rendered lines.
const SHORT_ID_CHARS: usize = 8;

/// Bounds `text` to at most `max_chars` characters. When it is cut, the last
/// kept character is `…`. Never splits a multi-byte character.
#[must_use]
pub fn bound_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// How an agent was started relative to its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunKind {
    /// The parent blocks on this child's result.
    Foreground,
    /// Detached: runs on its own while the parent continues or ends its turn.
    Background,
    /// Backed by a durable job that survives the parent session.
    Durable,
    /// The host cannot tell how the agent was started. Its parent may be
    /// blocked on it.
    Unknown,
}

impl AgentRunKind {
    fn label(self) -> &'static str {
        match self {
            Self::Foreground => "foreground",
            Self::Background => "background",
            Self::Durable => "durable",
            Self::Unknown => "unknown",
        }
    }

    /// False only for an agent that is known to run detached.
    fn may_block_parent(self) -> bool {
        matches!(self, Self::Foreground | Self::Unknown)
    }
}

/// Per-node lifecycle as shown to the user.
///
/// Invariant: a node is [`Self::WaitingOnChildren`] only when its own turn has
/// ended and every live child is itself `WaitingOnChildren` or running in the
/// background. See [`derive_activity`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentActivity {
    /// The node's own turn is active, or a foreground descendant is working.
    Working,
    /// Own turn ended; blocked only on the listed live children (ids), each of
    /// which is waiting or detached.
    WaitingOnChildren {
        /// Ids of the node's live children.
        children: Vec<String>,
    },
    /// Alive, but no own turn and no live children.
    Idle,
    /// Finished successfully.
    Completed,
    /// Finished with an error.
    Failed {
        /// Short, user-safe reason (bounded to [`MAX_TEXT_CHARS`]).
        reason: String,
    },
    /// Stopped on request.
    Cancelled,
}

impl AgentActivity {
    /// True for `Completed`, `Failed` and `Cancelled`.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed { .. } | Self::Cancelled
        )
    }
}

/// One agent in the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTreeNode {
    /// Session id of the agent.
    pub id: String,
    /// Parent session id; `None` only for the root.
    pub parent: Option<String>,
    /// Distance from the root (root = 0).
    pub depth: u32,
    /// Role name of the agent.
    pub role: String,
    /// Foreground, background or durable.
    pub kind: AgentRunKind,
    /// Current lifecycle state.
    pub activity: AgentActivity,
    /// Short task description (bounded).
    pub task: Option<String>,
    /// Start time, if known.
    pub started_at: Option<jiff::Timestamp>,
    /// Id of the backing job for durable agents.
    pub job_work_id: Option<String>,
    /// Latest milestone text (bounded).
    pub last_milestone: Option<String>,
    /// Tokens used so far.
    pub tokens: Option<u64>,
    /// Tool calls completed so far.
    pub tool_calls: Option<u32>,
    /// Model the agent talks to.
    pub model: Option<String>,
    /// Number of this node's direct children dropped from `nodes` by
    /// truncation. Must be 0 unless the snapshot is `truncated`. For a
    /// `WaitingOnChildren` node, every omitted child is covered by the
    /// producer's guarantee that it is waiting or detached (see
    /// [`AgentTreeSnapshot::bounded`]). Absent in older payloads (= 0).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_children: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl AgentTreeNode {
    /// Bounds every free-text field to [`MAX_TEXT_CHARS`].
    pub fn bound_texts(&mut self) {
        for text in [&mut self.task, &mut self.last_milestone]
            .into_iter()
            .flatten()
        {
            *text = bound_text(text, MAX_TEXT_CHARS);
        }
        if let AgentActivity::Failed { reason } = &mut self.activity {
            *reason = bound_text(reason, MAX_TEXT_CHARS);
        }
    }
}

/// A bounded, point-in-time view of the whole agent tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTreeSnapshot {
    /// Always [`AGENT_TREE_SCHEMA`] for snapshots built by this crate.
    pub schema_version: u32,
    /// When the snapshot was taken.
    pub generated_at: jiff::Timestamp,
    /// Session id of the root agent.
    pub root: String,
    /// Nodes in pre-order: every parent precedes its children.
    pub nodes: Vec<AgentTreeNode>,
    /// True when nodes were dropped to respect the node cap.
    pub truncated: bool,
    /// Number of nodes dropped (0 unless `truncated`).
    pub omitted: usize,
}

/// Reasons a snapshot is structurally invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentTreeError {
    /// `schema_version` is not [`AGENT_TREE_SCHEMA`].
    UnsupportedSchema(u32),
    /// Two nodes share an id.
    DuplicateId(String),
    /// The root node is missing, has a parent, or has a non-zero depth; or a
    /// second parentless node exists.
    InvalidRoot(String),
    /// A node names a parent that is not in the snapshot.
    Orphan {
        /// The orphaned node.
        id: String,
        /// The missing parent.
        parent: String,
    },
    /// Following parents from this node loops.
    Cycle(String),
    /// `depth` is not parent depth + 1.
    WrongDepth {
        /// The offending node.
        id: String,
        /// Depth implied by the parent.
        expected: u32,
        /// Depth found on the node.
        found: u32,
    },
    /// A `WaitingOnChildren` entry is not a live child of that node.
    BadWaitingChild {
        /// The waiting node.
        id: String,
        /// The offending child reference.
        child: String,
    },
    /// `WaitingOnChildren` with no children in a non-truncated snapshot.
    EmptyWaiting(String),
    /// A `WaitingOnChildren` list names the same child twice.
    DuplicateWaitingChild {
        /// The waiting node.
        id: String,
        /// The repeated child reference.
        child: String,
    },
    /// A live child present in the snapshot is missing from its parent's
    /// `WaitingOnChildren` list.
    UnlistedLiveChild {
        /// The waiting node.
        id: String,
        /// The live child that is not listed.
        child: String,
    },
    /// A foreground child of a `WaitingOnChildren` node is not itself waiting,
    /// so somebody in the subtree is still working.
    ForegroundChildNotWaiting {
        /// The waiting node.
        id: String,
        /// The foreground child that is not waiting.
        child: String,
    },
    /// `omitted_children` is inconsistent with `truncated` or with the
    /// children the node's waiting list names but the snapshot lacks.
    BadOmission(String),
}

impl fmt::Display for AgentTreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchema(v) => write!(f, "unsupported agent tree schema {v}"),
            Self::DuplicateId(id) => write!(f, "duplicate node id {id}"),
            Self::InvalidRoot(why) => write!(f, "invalid root: {why}"),
            Self::Orphan { id, parent } => write!(f, "node {id} has unknown parent {parent}"),
            Self::Cycle(id) => write!(f, "parent cycle through node {id}"),
            Self::WrongDepth {
                id,
                expected,
                found,
            } => write!(f, "node {id} has depth {found}, expected {expected}"),
            Self::BadWaitingChild { id, child } => {
                write!(f, "node {id} waits on {child}, which is not a live child")
            }
            Self::EmptyWaiting(id) => write!(f, "node {id} is waiting on no children"),
            Self::DuplicateWaitingChild { id, child } => {
                write!(f, "node {id} lists waiting child {child} more than once")
            }
            Self::UnlistedLiveChild { id, child } => {
                write!(
                    f,
                    "node {id} is waiting but does not list live child {child}"
                )
            }
            Self::ForegroundChildNotWaiting { id, child } => write!(
                f,
                "node {id} is waiting but foreground child {child} is not waiting"
            ),
            Self::BadOmission(id) => write!(f, "node {id} has inconsistent omitted_children"),
        }
    }
}

impl std::error::Error for AgentTreeError {}

impl AgentTreeSnapshot {
    /// Builds a bounded snapshot from an arbitrary node list.
    ///
    /// Nodes are re-ordered into pre-order from `root` (siblings keep their
    /// input order), nodes unreachable from the root are dropped, and at most
    /// `max_nodes` (at least 1) leading nodes are kept. A pre-order prefix is
    /// always connected, so parents stay before their children. Dropped nodes
    /// are counted in `omitted` and `truncated` is set; each kept node records
    /// how many of its direct children were dropped in `omitted_children`. A
    /// `WaitingOnChildren` node with a dropped live foreground child that is not
    /// itself waiting cannot be proven waiting, so it is demoted to `Working`.
    /// Free-text fields are bounded to [`MAX_TEXT_CHARS`].
    #[must_use]
    pub fn bounded(
        generated_at: jiff::Timestamp,
        root: String,
        nodes: Vec<AgentTreeNode>,
        max_nodes: usize,
    ) -> Self {
        let total = nodes.len();
        let mut by_parent: HashMap<Option<String>, Vec<usize>> = HashMap::new();
        for (i, node) in nodes.iter().enumerate() {
            by_parent.entry(node.parent.clone()).or_default().push(i);
        }
        let start = nodes
            .iter()
            .position(|n| n.id == root && n.parent.is_none());
        let mut order: Vec<usize> = Vec::new();
        let mut seen: HashSet<usize> = HashSet::new();
        let mut stack: Vec<usize> = start.into_iter().collect();
        while let Some(i) = stack.pop() {
            if !seen.insert(i) {
                continue;
            }
            order.push(i);
            if let Some(children) = by_parent.get(&Some(nodes[i].id.clone())) {
                stack.extend(children.iter().rev().copied());
            }
        }
        order.truncate(max_nodes.max(1));
        let kept: HashSet<usize> = order.iter().copied().collect();
        let kept_ids: HashSet<&str> = order.iter().map(|&i| nodes[i].id.as_str()).collect();
        let mut dropped: HashMap<String, (u32, bool)> = HashMap::new();
        for (i, node) in nodes.iter().enumerate() {
            let Some(parent) = node.parent.as_deref() else {
                continue;
            };
            if kept.contains(&i) || !kept_ids.contains(parent) {
                continue;
            }
            let entry = dropped.entry(parent.to_owned()).or_default();
            entry.0 = entry.0.saturating_add(1);
            let blocking = node.kind.may_block_parent()
                && !node.activity.is_terminal()
                && !matches!(node.activity, AgentActivity::WaitingOnChildren { .. });
            entry.1 |= blocking;
        }
        let mut slots: Vec<Option<AgentTreeNode>> = nodes.into_iter().map(Some).collect();
        let mut out: Vec<AgentTreeNode> = order.iter().filter_map(|&i| slots[i].take()).collect();
        for node in &mut out {
            node.bound_texts();
            if let Some(&(count, blocking)) = dropped.get(&node.id) {
                node.omitted_children = count;
                if blocking && matches!(node.activity, AgentActivity::WaitingOnChildren { .. }) {
                    node.activity = AgentActivity::Working;
                }
            }
        }
        let omitted = total - out.len();
        Self {
            schema_version: AGENT_TREE_SCHEMA,
            generated_at,
            root,
            nodes: out,
            truncated: omitted > 0,
            omitted,
        }
    }

    /// Checks structural invariants: supported schema, unique ids, a single
    /// root (parentless, depth 0), existing parents, no cycles,
    /// `depth == parent depth + 1`, and that every `WaitingOnChildren` entry is
    /// a live (non-terminal) child of that node.
    ///
    /// A `WaitingOnChildren` list must be exactly the node's live direct
    /// children in the snapshot (no duplicates, none missing) and every
    /// foreground live child must itself be waiting; background and durable
    /// children are detached. `omitted_children` must be 0 in a non-truncated
    /// snapshot. In a truncated snapshot, listed ids absent from `nodes` are
    /// tolerated only up to the node's `omitted_children`.
    ///
    /// # Errors
    /// Returns the first violated invariant as an [`AgentTreeError`].
    pub fn validate(&self) -> Result<(), AgentTreeError> {
        if self.schema_version != AGENT_TREE_SCHEMA {
            return Err(AgentTreeError::UnsupportedSchema(self.schema_version));
        }
        let mut index: HashMap<&str, &AgentTreeNode> = HashMap::new();
        for node in &self.nodes {
            if index.insert(node.id.as_str(), node).is_some() {
                return Err(AgentTreeError::DuplicateId(node.id.clone()));
            }
        }
        let Some(root) = index.get(self.root.as_str()) else {
            return Err(AgentTreeError::InvalidRoot(format!(
                "root {} not in snapshot",
                self.root
            )));
        };
        if root.parent.is_some() || root.depth != 0 {
            return Err(AgentTreeError::InvalidRoot(format!(
                "root {} must have no parent and depth 0",
                self.root
            )));
        }
        for node in &self.nodes {
            match &node.parent {
                None if node.id != self.root => {
                    return Err(AgentTreeError::InvalidRoot(format!(
                        "second parentless node {}",
                        node.id
                    )));
                }
                Some(parent) if !index.contains_key(parent.as_str()) => {
                    return Err(AgentTreeError::Orphan {
                        id: node.id.clone(),
                        parent: parent.clone(),
                    });
                }
                _ => {}
            }
        }
        for node in &self.nodes {
            let mut current = node;
            let mut steps = 0usize;
            while let Some(parent) = current.parent.as_deref() {
                steps += 1;
                if steps > self.nodes.len() {
                    return Err(AgentTreeError::Cycle(node.id.clone()));
                }
                match index.get(parent) {
                    Some(next) => current = next,
                    None => break,
                }
            }
        }
        for node in &self.nodes {
            let Some(parent) = node.parent.as_deref().and_then(|p| index.get(p)) else {
                continue;
            };
            let expected = parent.depth.saturating_add(1);
            if node.depth != expected {
                return Err(AgentTreeError::WrongDepth {
                    id: node.id.clone(),
                    expected,
                    found: node.depth,
                });
            }
        }
        let mut live_children: HashMap<&str, Vec<&AgentTreeNode>> = HashMap::new();
        for node in &self.nodes {
            if node.omitted_children > 0 && !self.truncated {
                return Err(AgentTreeError::BadOmission(node.id.clone()));
            }
            if let Some(parent) = node.parent.as_deref()
                && !node.activity.is_terminal()
            {
                live_children.entry(parent).or_default().push(node);
            }
        }
        for node in &self.nodes {
            let AgentActivity::WaitingOnChildren { children } = &node.activity else {
                continue;
            };
            if children.is_empty() && !self.truncated {
                return Err(AgentTreeError::EmptyWaiting(node.id.clone()));
            }
            let mut listed: HashSet<&str> = HashSet::new();
            let mut missing = 0u32;
            for child in children {
                if !listed.insert(child.as_str()) {
                    return Err(AgentTreeError::DuplicateWaitingChild {
                        id: node.id.clone(),
                        child: child.clone(),
                    });
                }
                match index.get(child.as_str()) {
                    Some(c)
                        if c.parent.as_deref() == Some(node.id.as_str())
                            && !c.activity.is_terminal() => {}
                    None if self.truncated => missing = missing.saturating_add(1),
                    _ => {
                        return Err(AgentTreeError::BadWaitingChild {
                            id: node.id.clone(),
                            child: child.clone(),
                        });
                    }
                }
            }
            if missing > node.omitted_children {
                return Err(AgentTreeError::BadOmission(node.id.clone()));
            }
            for live in live_children.get(node.id.as_str()).into_iter().flatten() {
                if !listed.contains(live.id.as_str()) {
                    return Err(AgentTreeError::UnlistedLiveChild {
                        id: node.id.clone(),
                        child: live.id.clone(),
                    });
                }
                if live.kind.may_block_parent()
                    && !matches!(live.activity, AgentActivity::WaitingOnChildren { .. })
                {
                    return Err(AgentTreeError::ForegroundChildNotWaiting {
                        id: node.id.clone(),
                        child: live.id.clone(),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Terminal outcome of an agent, as input to [`derive_activity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentTerminal {
    /// Finished successfully.
    Completed,
    /// Finished with an error.
    Failed(String),
    /// Stopped on request.
    Cancelled,
}

/// Raw per-node facts from which [`derive_activity`] computes activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeFacts {
    /// Session id.
    pub id: String,
    /// Parent session id; `None` for the root. Unknown parents are treated as
    /// "no parent".
    pub parent: Option<String>,
    /// True while the node's own turn is running.
    pub own_turn_active: bool,
    /// `Some` once the node has finished.
    pub terminal: Option<AgentTerminal>,
    /// True when the node runs detached (background/durable), so its parent
    /// need not be considered blocked on it.
    pub detached: bool,
}

/// Derives each node's [`AgentActivity`] bottom-up. Returns one entry per input
/// fact, in input order.
///
/// Rules, applied per node after its children are resolved:
/// 1. A terminal node reports its terminal state (`Completed`, `Failed`
///    with the reason bounded to [`MAX_TEXT_CHARS`], `Cancelled`), whatever its
///    children do.
/// 2. Own turn active: `Working`.
/// 3. Own turn ended and no live (non-terminal) child: `Idle`.
/// 4. Own turn ended and every live child is `WaitingOnChildren` or
///    `detached`: `WaitingOnChildren` listing all live children.
/// 5. Otherwise some live non-detached child is not waiting: `Working` if any
///    such child is `Working`, else (they are all `Idle`) `Idle`.
///
/// Parent cycles in the input do not hang: a node reached again while it is
/// being resolved counts as `Working`. Recursion depth equals tree depth.
#[must_use]
pub fn derive_activity(facts: &[NodeFacts]) -> Vec<(String, AgentActivity)> {
    let mut first: HashMap<&str, usize> = HashMap::new();
    for (i, f) in facts.iter().enumerate() {
        first.entry(f.id.as_str()).or_insert(i);
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); facts.len()];
    for (i, f) in facts.iter().enumerate() {
        if let Some(&p) = f.parent.as_deref().and_then(|p| first.get(p))
            && p != i
            && first.get(f.id.as_str()) == Some(&i)
        {
            children[p].push(i);
        }
    }
    let mut memo: Vec<Option<AgentActivity>> = vec![None; facts.len()];
    let mut visiting = vec![false; facts.len()];
    for i in 0..facts.len() {
        resolve(i, facts, &children, &mut memo, &mut visiting);
    }
    facts
        .iter()
        .zip(memo)
        .map(|(f, a)| (f.id.clone(), a.unwrap_or(AgentActivity::Working)))
        .collect()
}

fn resolve(
    i: usize,
    facts: &[NodeFacts],
    children: &[Vec<usize>],
    memo: &mut [Option<AgentActivity>],
    visiting: &mut [bool],
) -> AgentActivity {
    if let Some(done) = &memo[i] {
        return done.clone();
    }
    if visiting[i] {
        return AgentActivity::Working;
    }
    visiting[i] = true;
    let fact = &facts[i];
    let result = if let Some(t) = &fact.terminal {
        for &c in &children[i] {
            resolve(c, facts, children, memo, visiting);
        }
        match t {
            AgentTerminal::Completed => AgentActivity::Completed,
            AgentTerminal::Failed(r) => AgentActivity::Failed {
                reason: bound_text(r, MAX_TEXT_CHARS),
            },
            AgentTerminal::Cancelled => AgentActivity::Cancelled,
        }
    } else {
        let mut live: Vec<(usize, AgentActivity)> = Vec::new();
        for &c in &children[i] {
            let act = resolve(c, facts, children, memo, visiting);
            if facts[c].terminal.is_none() {
                live.push((c, act));
            }
        }
        if fact.own_turn_active {
            AgentActivity::Working
        } else if live.is_empty() {
            AgentActivity::Idle
        } else {
            let satisfied = |c: usize, a: &AgentActivity| {
                facts[c].detached || matches!(a, AgentActivity::WaitingOnChildren { .. })
            };
            if live.iter().all(|(c, a)| satisfied(*c, a)) {
                AgentActivity::WaitingOnChildren {
                    children: live.iter().map(|(c, _)| facts[*c].id.clone()).collect(),
                }
            } else if live
                .iter()
                .any(|(c, a)| !satisfied(*c, a) && matches!(a, AgentActivity::Working))
            {
                AgentActivity::Working
            } else {
                AgentActivity::Idle
            }
        }
    };
    visiting[i] = false;
    memo[i] = Some(result.clone());
    result
}

/// `agents.graph` (feature `agent_graph_v1`): the agents and jobs of one
/// session as one graph. A read with the visibility of the session.
pub const METHOD_AGENT_GRAPH: &str = "agents.graph";

/// Most agents in the tree of one [`AgentGraph`], the root included.
pub const MAX_GRAPH_NODES: usize = 200;

/// Most agents without a known parent in one [`AgentGraph`].
pub const MAX_GRAPH_ORPHANS: usize = 50;

/// Longest revision (bytes) of an [`AgentGraph`].
pub const MAX_GRAPH_REVISION_BYTES: usize = 128;

/// Longest agent id (bytes) a graph takes.
const MAX_GRAPH_ID_BYTES: usize = 256;

/// Domain of the revision hash.
const GRAPH_REVISION_DOMAIN: &str = "agent-graph.v1";

/// `agents.graph` parameters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentGraphParams {
    /// The session whose agents and jobs are read.
    pub session_id: SessionId,
    /// Revision the client already shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// `agents.graph` result. Grants nothing: an agent is stopped with
/// `agents.stop` and its own admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentGraph {
    /// Changes with the content, never with the time of the read.
    pub revision: String,
    /// Host time of this read.
    pub checked_at: jiff::Timestamp,
    /// The content still is that of [`AgentGraphParams::after`] and is left out.
    #[serde(default)]
    pub unchanged: bool,
    /// The session's agent and everything below it; `None` only when `unchanged`.
    #[serde(default)]
    pub tree: Option<AgentTreeSnapshot>,
    /// Agents with an unknown parent (`depth` 0, a known id of the missing
    /// parent is kept), each followed by its descendants.
    #[serde(default)]
    pub orphans: Vec<AgentTreeNode>,
    /// Orphans left out because of [`MAX_GRAPH_ORPHANS`].
    #[serde(default)]
    pub orphans_omitted: u32,
    /// Jobs of the session, active ones first. `None`: the host cannot tell;
    /// never read it as "no jobs".
    #[serde(default)]
    pub jobs: Option<Vec<JobRow>>,
    /// The session may have more jobs than listed.
    #[serde(default)]
    pub jobs_truncated: bool,
}

/// One agent as the host knows it, input of [`AgentGraph::build`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphAgent {
    /// Session id of the agent.
    pub id: String,
    /// Direct parent, when known. Ignored for the root.
    pub parent: Option<String>,
    /// Role name.
    pub role: String,
    /// How the agent was started.
    pub kind: AgentRunKind,
    /// True while the agent's own turn is running.
    pub own_turn_active: bool,
    /// `Some` once the agent has finished.
    pub terminal: Option<AgentTerminal>,
    /// Short task description.
    pub task: Option<String>,
    /// Start time, if known.
    pub started_at: Option<jiff::Timestamp>,
    /// Id of the backing job.
    pub job_work_id: Option<String>,
    /// Latest milestone text.
    pub last_milestone: Option<String>,
    /// Tokens used so far, if known.
    pub tokens: Option<u64>,
    /// Tool calls completed so far, if known.
    pub tool_calls: Option<u32>,
    /// Model the agent talks to.
    pub model: Option<String>,
}

impl GraphAgent {
    fn facts(&self) -> NodeFacts {
        NodeFacts {
            id: self.id.clone(),
            parent: self.parent.clone(),
            own_turn_active: self.own_turn_active,
            terminal: self.terminal.clone(),
            detached: !self.kind.may_block_parent(),
        }
    }

    fn into_node(self, activity: AgentActivity) -> AgentTreeNode {
        let mut node = AgentTreeNode {
            id: self.id,
            parent: self.parent,
            depth: 0,
            role: bound_text(&self.role, MAX_TEXT_CHARS),
            kind: self.kind,
            activity,
            task: self.task,
            started_at: self.started_at,
            job_work_id: self.job_work_id,
            last_milestone: self.last_milestone,
            tokens: self.tokens,
            tool_calls: self.tool_calls,
            model: self.model.map(|model| bound_text(&model, MAX_TEXT_CHARS)),
            omitted_children: 0,
        };
        node.bound_texts();
        node
    }
}

/// Why an `agents.graph` result cannot be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentGraphError {
    /// The tree itself is invalid.
    Tree(AgentTreeError),
    /// The named part contradicts the request or the bounds.
    Invalid(&'static str),
}

impl fmt::Display for AgentGraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tree(error) => error.fmt(f),
            Self::Invalid(what) => write!(f, "invalid agent graph: {what}"),
        }
    }
}

impl std::error::Error for AgentGraphError {}

impl AgentGraph {
    /// Builds the graph below `root`. `jobs` are the job rows and whether
    /// more exist; `None` when the host cannot tell.
    ///
    /// The result does not depend on the order of `agents`, except that the
    /// first of two agents with one id wins. Agents without a usable id are
    /// left out. An agent whose parent is unknown is never attached to another
    /// one: it goes to [`Self::orphans`]. Finished agents are dropped first.
    ///
    /// # Errors
    /// The content could not be hashed.
    pub fn build(
        checked_at: jiff::Timestamp,
        mut root: GraphAgent,
        agents: Vec<GraphAgent>,
        jobs: Option<(Vec<JobRow>, bool)>,
    ) -> Result<Self, serde_json::Error> {
        root.parent = None;
        let root_id = root.id.clone();
        let mut known = HashSet::from([root_id.clone()]);
        let mut all: Vec<GraphAgent> = agents
            .into_iter()
            .filter(|agent| {
                (1..=MAX_GRAPH_ID_BYTES).contains(&agent.id.len()) && known.insert(agent.id.clone())
            })
            .collect();
        all.sort_by(|a, b| {
            (a.terminal.is_some(), a.started_at, &a.id).cmp(&(
                b.terminal.is_some(),
                b.started_at,
                &b.id,
            ))
        });
        all.insert(0, root);
        let facts: Vec<NodeFacts> = all.iter().map(GraphAgent::facts).collect();
        let nodes = all
            .into_iter()
            .zip(derive_activity(&facts))
            .map(|(agent, (_, activity))| agent.into_node(activity))
            .collect();
        // Before `bounded`, which counts what it cannot reach as omitted.
        let (nodes, mut orphans) = split_orphans(nodes);
        let tree = AgentTreeSnapshot::bounded(checked_at, root_id, nodes, MAX_GRAPH_NODES);
        let orphans_omitted =
            u32::try_from(orphans.len().saturating_sub(MAX_GRAPH_ORPHANS)).unwrap_or(u32::MAX);
        orphans.truncate(MAX_GRAPH_ORPHANS);
        let (jobs, jobs_truncated) = match jobs {
            Some((mut rows, more)) => {
                let limit = MAX_OVERVIEW_ROWS as usize;
                let truncated = more || rows.len() > limit;
                rows.truncate(limit);
                (Some(rows), truncated)
            }
            None => (None, false),
        };
        // The time a job runs so far differs with every read.
        let mut settled = jobs.clone();
        for row in settled.iter_mut().flatten() {
            if row.finished_ms.is_none() {
                row.duration_ms = None;
            }
        }
        let revision = crate::agent_tools::digest(&(
            GRAPH_REVISION_DOMAIN,
            &tree.root,
            &tree.nodes,
            tree.truncated,
            tree.omitted,
            &orphans,
            orphans_omitted,
            &settled,
            jobs_truncated,
        ))?
        .to_string();
        Ok(Self {
            revision,
            checked_at,
            unchanged: false,
            tree: Some(tree),
            orphans,
            orphans_omitted,
            jobs,
            jobs_truncated,
        })
    }

    /// Leaves the content out when the client already shows it.
    #[must_use]
    pub fn since(self, after: Option<&str>) -> Self {
        if after != Some(self.revision.as_str()) {
            return self;
        }
        Self {
            revision: self.revision,
            checked_at: self.checked_at,
            unchanged: true,
            tree: None,
            orphans: Vec::new(),
            orphans_omitted: 0,
            jobs: None,
            jobs_truncated: false,
        }
    }

    /// Checks the answer to `params` before anything of it is shown.
    ///
    /// # Errors
    /// The first contradiction found.
    pub fn validate(&self, params: &AgentGraphParams) -> Result<(), AgentGraphError> {
        let require = |holds: bool, what: &'static str| {
            if holds {
                Ok(())
            } else {
                Err(AgentGraphError::Invalid(what))
            }
        };
        require(
            (1..=MAX_GRAPH_REVISION_BYTES).contains(&self.revision.len()),
            "revision",
        )?;
        if self.unchanged {
            return require(
                params.after.as_ref() == Some(&self.revision)
                    && self.tree.is_none()
                    && self.orphans.is_empty()
                    && self.jobs.is_none(),
                "unchanged",
            );
        }
        let tree = self
            .tree
            .as_ref()
            .ok_or(AgentGraphError::Invalid("missing tree"))?;
        tree.validate().map_err(AgentGraphError::Tree)?;
        require(tree.root == params.session_id.as_str(), "root")?;
        require(tree.nodes.len() <= MAX_GRAPH_NODES, "too many agents")?;
        require(self.orphans.len() <= MAX_GRAPH_ORPHANS, "too many orphans")?;
        let placed: HashSet<&str> = tree.nodes.iter().map(|node| node.id.as_str()).collect();
        let mut seen = placed.clone();
        for orphan in &self.orphans {
            require(seen.insert(&orphan.id), "duplicate orphan")?;
            require(
                orphan
                    .parent
                    .as_deref()
                    .is_none_or(|parent| !placed.contains(parent)),
                "orphan with a known parent",
            )?;
        }
        require(
            self.jobs
                .as_ref()
                .is_none_or(|jobs| jobs.len() <= MAX_OVERVIEW_ROWS as usize),
            "too many jobs",
        )
    }
}

/// Splits `nodes` (the root first, ids unique) into the tree below the root
/// and the rest, both in pre-order, and sets every depth. An agent of a parent
/// cycle counts as one without a known parent.
fn split_orphans(nodes: Vec<AgentTreeNode>) -> (Vec<AgentTreeNode>, Vec<AgentTreeNode>) {
    let count = nodes.len();
    let parents: Vec<Option<usize>> = {
        let index: HashMap<&str, usize> = nodes
            .iter()
            .enumerate()
            .map(|(at, node)| (node.id.as_str(), at))
            .collect();
        nodes
            .iter()
            .map(|node| {
                node.parent
                    .as_deref()
                    .and_then(|parent| index.get(parent).copied())
            })
            .collect()
    };
    let in_cycle = |start: usize| {
        let mut current = parents[start];
        for _ in 0..count {
            match current {
                Some(at) if at == start => return true,
                Some(at) => current = parents[at],
                None => return false,
            }
        }
        false
    };
    // Without the links into a cycle this is a forest, so every walk ends.
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut tops = Vec::new();
    for (at, parent) in parents.iter().enumerate().skip(1) {
        match parent {
            Some(parent) if !in_cycle(at) => children[*parent].push(at),
            _ => tops.push(at),
        }
    }
    let mut slots: Vec<Option<AgentTreeNode>> = nodes.into_iter().map(Some).collect();
    let mut walk = |starts: &[usize]| {
        let mut out = Vec::new();
        let mut stack: Vec<(usize, u32)> = starts.iter().rev().map(|&at| (at, 0)).collect();
        while let Some((at, depth)) = stack.pop() {
            if let Some(mut node) = slots.get_mut(at).and_then(Option::take) {
                node.depth = depth;
                out.push(node);
            }
            let below = depth.saturating_add(1);
            stack.extend(children[at].iter().rev().map(|&child| (child, below)));
        }
        out
    };
    let tree = walk(&[0]);
    let orphans = walk(&tops);
    (tree, orphans)
}

/// Glyph set and connectors for the renderers.
struct Style {
    working: &'static str,
    waiting: &'static str,
    idle: &'static str,
    completed: &'static str,
    failed: &'static str,
    cancelled: &'static str,
    branch: &'static str,
    last: &'static str,
    pipe: &'static str,
    blank: &'static str,
    ellipsis: &'static str,
}

const UNICODE: Style = Style {
    working: "⏳",
    waiting: "⏸",
    idle: "💤",
    completed: "✅",
    failed: "❌",
    cancelled: "⛔",
    branch: "├─ ",
    last: "└─ ",
    pipe: "│  ",
    blank: "   ",
    ellipsis: "…",
};

const ASCII: Style = Style {
    working: "[*]",
    waiting: "[~]",
    idle: "[z]",
    completed: "[+]",
    failed: "[!]",
    cancelled: "[x]",
    branch: "|- ",
    last: "`- ",
    pipe: "|  ",
    blank: "   ",
    ellipsis: "...",
};

/// Renders the tree as plain text with emoji glyphs, one line per node:
/// `<glyph> <role> <short id> [<kind>] <detail>`, plus a final
/// `… N more agents not shown` line when the snapshot is truncated.
#[must_use]
pub fn render_tree_text(snapshot: &AgentTreeSnapshot) -> String {
    render_tree(snapshot, &UNICODE)
}

/// Like [`render_tree_text`] but ASCII-only, for channels that cannot show
/// emoji or box-drawing characters.
#[must_use]
pub fn render_tree_ascii(snapshot: &AgentTreeSnapshot) -> String {
    render_tree(snapshot, &ASCII)
}

fn one_line(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    bound_text(flat.trim(), max)
}

fn render_tree(snapshot: &AgentTreeSnapshot, style: &Style) -> String {
    let mut children: HashMap<&str, Vec<&AgentTreeNode>> = HashMap::new();
    for node in &snapshot.nodes {
        if let Some(p) = node.parent.as_deref() {
            children.entry(p).or_default().push(node);
        }
    }
    let mut out = String::new();
    let mut seen: HashSet<&str> = HashSet::new();
    // (node, prefix for its own line, prefix for its children)
    let mut stack: Vec<(&AgentTreeNode, String, String)> = snapshot
        .nodes
        .iter()
        .filter(|n| n.id == snapshot.root)
        .take(1)
        .map(|n| (n, String::new(), String::new()))
        .collect();
    while let Some((node, line_prefix, child_prefix)) = stack.pop() {
        if !seen.insert(node.id.as_str()) {
            continue;
        }
        out.push_str(&line_prefix);
        out.push_str(&node_line(node, style));
        out.push('\n');
        if let Some(kids) = children.get(node.id.as_str()) {
            let n = kids.len();
            for (k, kid) in kids.iter().enumerate().rev() {
                let (conn, cont) = if k + 1 == n {
                    (style.last, style.blank)
                } else {
                    (style.branch, style.pipe)
                };
                stack.push((
                    kid,
                    format!("{child_prefix}{conn}"),
                    format!("{child_prefix}{cont}"),
                ));
            }
        }
    }
    if snapshot.truncated {
        let noun = if snapshot.omitted == 1 {
            "agent"
        } else {
            "agents"
        };
        out.push_str(&format!(
            "{} {} more {noun} not shown\n",
            style.ellipsis, snapshot.omitted
        ));
    }
    out
}

fn node_line(node: &AgentTreeNode, style: &Style) -> String {
    let glyph = match &node.activity {
        AgentActivity::Working => style.working,
        AgentActivity::WaitingOnChildren { .. } => style.waiting,
        AgentActivity::Idle => style.idle,
        AgentActivity::Completed => style.completed,
        AgentActivity::Failed { .. } => style.failed,
        AgentActivity::Cancelled => style.cancelled,
    };
    let short: String = node.id.chars().take(SHORT_ID_CHARS).collect();
    let mut line = format!(
        "{glyph} {} {short} [{}]",
        one_line(&node.role, 40),
        node.kind.label()
    );
    match &node.activity {
        AgentActivity::WaitingOnChildren { children } => {
            line.push_str(&format!(" waiting on {}", children.len()));
        }
        AgentActivity::Failed { reason } => {
            line.push_str(&format!(
                " failed: {}",
                one_line(reason, RENDER_MILESTONE_CHARS)
            ));
        }
        _ => {}
    }
    if let Some(m) = &node.last_milestone {
        let m = one_line(m, RENDER_MILESTONE_CHARS);
        if !m.is_empty() {
            line.push_str(" - ");
            line.push_str(&m);
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn ts() -> jiff::Timestamp {
        jiff::Timestamp::constant(1_700_000_000, 0)
    }

    fn node(id: &str, parent: Option<&str>, depth: u32, activity: AgentActivity) -> AgentTreeNode {
        AgentTreeNode {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            depth,
            role: format!("role-{id}"),
            kind: AgentRunKind::Foreground,
            activity,
            task: None,
            started_at: None,
            job_work_id: None,
            last_milestone: None,
            tokens: None,
            tool_calls: None,
            model: None,
            omitted_children: 0,
        }
    }

    fn snap(nodes: Vec<AgentTreeNode>) -> AgentTreeSnapshot {
        AgentTreeSnapshot {
            schema_version: AGENT_TREE_SCHEMA,
            generated_at: ts(),
            root: "root".to_owned(),
            nodes,
            truncated: false,
            omitted: 0,
        }
    }

    fn waiting(ids: &[&str]) -> AgentActivity {
        AgentActivity::WaitingOnChildren {
            children: ids.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn valid_nodes() -> Vec<AgentTreeNode> {
        vec![
            node("root", None, 0, waiting(&["a", "b"])),
            bg(node("a", Some("root"), 1, AgentActivity::Working)),
            bg(node("b", Some("root"), 1, AgentActivity::Idle)),
        ]
    }

    fn bg(mut n: AgentTreeNode) -> AgentTreeNode {
        n.kind = AgentRunKind::Background;
        n
    }

    #[test]
    fn validate_rejects_omitted_working_foreground_child() {
        // root lists only the background child; foreground "fg" works.
        let nodes = vec![
            node("root", None, 0, waiting(&["bg"])),
            bg(node("bg", Some("root"), 1, AgentActivity::Working)),
            node("fg", Some("root"), 1, AgentActivity::Working),
        ];
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::UnlistedLiveChild { child, .. } if child == "fg"
        )));
        // Listed, but working foreground child.
        let nodes = vec![
            node("root", None, 0, waiting(&["bg", "fg"])),
            bg(node("bg", Some("root"), 1, AgentActivity::Working)),
            node("fg", Some("root"), 1, AgentActivity::Working),
        ];
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::ForegroundChildNotWaiting { child, .. } if child == "fg"
        )));
    }

    #[test]
    fn validate_rejects_duplicate_waiting_child() {
        let mut nodes = valid_nodes();
        nodes[0].activity = waiting(&["a", "b", "a"]);
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::DuplicateWaitingChild { child, .. } if child == "a"
        )));
    }

    #[test]
    fn validate_omission_semantics() {
        // Non-truncated: omitted_children must be 0.
        let mut nodes = valid_nodes();
        nodes[0].omitted_children = 1;
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::BadOmission(_)
        )));
        // Truncated: a listed-but-absent child needs omitted_children cover.
        let mk = |omitted| {
            let mut root = node("root", None, 0, waiting(&["a", "gone"]));
            root.omitted_children = omitted;
            let mut s = snap(vec![
                root,
                bg(node("a", Some("root"), 1, AgentActivity::Working)),
            ]);
            s.truncated = true;
            s.omitted = 1;
            s
        };
        assert!(mk(1).validate().is_ok());
        assert!(is_err_matching(mk(0).validate(), |e| matches!(
            e,
            AgentTreeError::BadOmission(_)
        )));
    }

    #[test]
    fn bounded_demotes_waiting_when_foreground_child_omitted() -> TestResult {
        let nodes = vec![
            node("root", None, 0, waiting(&["fg", "bg"])),
            bg(node("bg", Some("root"), 1, AgentActivity::Working)),
            node("fg", Some("root"), 1, AgentActivity::Working),
        ];
        let s = AgentTreeSnapshot::bounded(ts(), "root".to_owned(), nodes, 2);
        assert!(s.truncated);
        assert_eq!(s.nodes[0].omitted_children, 1);
        assert_eq!(s.nodes[0].activity, AgentActivity::Working);
        s.validate().map_err(ctx("demoted snapshot"))?;
        // Omitted background child keeps the waiting state.
        let nodes = vec![
            node("root", None, 0, waiting(&["fg", "bg"])),
            node("fg", Some("root"), 1, waiting(&["x"])),
            bg(node("x", Some("fg"), 2, AgentActivity::Working)),
            bg(node("bg", Some("root"), 1, AgentActivity::Working)),
        ];
        let s = AgentTreeSnapshot::bounded(ts(), "root".to_owned(), nodes, 3);
        assert_eq!(s.nodes[0].omitted_children, 1);
        assert!(matches!(
            s.nodes[0].activity,
            AgentActivity::WaitingOnChildren { .. }
        ));
        s.validate().map_err(ctx("kept waiting"))
    }

    #[test]
    fn node_without_omitted_children_deserializes_to_zero() -> TestResult {
        let n = node("x", None, 0, AgentActivity::Idle);
        let mut v = serde_json::to_value(&n).map_err(ctx("ser"))?;
        assert!(v.get("omitted_children").is_none());
        v.as_object_mut().map(|o| o.remove("omitted_children"));
        let back: AgentTreeNode = serde_json::from_value(v).map_err(ctx("de"))?;
        assert_eq!(back.omitted_children, 0);
        Ok(())
    }

    fn is_err_matching(r: Result<(), AgentTreeError>, f: impl Fn(&AgentTreeError) -> bool) -> bool {
        matches!(r, Err(ref e) if f(e))
    }

    #[test]
    fn valid_snapshot_passes() -> TestResult {
        // validate checks references only; it does not re-derive activity.
        snap(valid_nodes())
            .validate()
            .map_err(ctx("valid snapshot"))
    }

    #[test]
    fn validate_rejects_duplicate_id() {
        let mut nodes = valid_nodes();
        nodes.push(node("a", Some("root"), 1, AgentActivity::Idle));
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::DuplicateId(id) if id == "a"
        )));
    }

    #[test]
    fn validate_rejects_missing_root_and_second_root() {
        let mut s = snap(valid_nodes());
        s.root = "nope".to_owned();
        assert!(is_err_matching(s.validate(), |e| matches!(
            e,
            AgentTreeError::InvalidRoot(_)
        )));
        let mut nodes = valid_nodes();
        nodes.push(node("x", None, 0, AgentActivity::Idle));
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::InvalidRoot(_)
        )));
    }

    #[test]
    fn validate_rejects_orphan() {
        let mut nodes = valid_nodes();
        nodes.push(node("c", Some("ghost"), 1, AgentActivity::Idle));
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::Orphan { id, parent } if id == "c" && parent == "ghost"
        )));
    }

    #[test]
    fn validate_rejects_wrong_depth() {
        let mut nodes = valid_nodes();
        nodes[1].depth = 3;
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::WrongDepth { id, expected: 1, found: 3 } if id == "a"
        )));
    }

    #[test]
    fn validate_rejects_cycle() {
        let nodes = vec![
            node("root", None, 0, AgentActivity::Idle),
            node("x", Some("y"), 1, AgentActivity::Idle),
            node("y", Some("x"), 2, AgentActivity::Idle),
        ];
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::Cycle(_)
        )));
    }

    #[test]
    fn validate_rejects_bad_waiting_children() {
        // Unknown child.
        let mut nodes = valid_nodes();
        nodes[0].activity = waiting(&["zzz"]);
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::BadWaitingChild { child, .. } if child == "zzz"
        )));
        // Terminal child is not live.
        let mut nodes = valid_nodes();
        nodes[2].activity = AgentActivity::Completed;
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::BadWaitingChild { child, .. } if child == "b"
        )));
        // Grandchild is not a child of this node.
        let nodes = vec![
            node("root", None, 0, waiting(&["g"])),
            node("a", Some("root"), 1, AgentActivity::Working),
            node("g", Some("a"), 2, AgentActivity::Working),
        ];
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::BadWaitingChild { child, .. } if child == "g"
        )));
        // Empty list.
        let nodes = vec![node("root", None, 0, waiting(&[]))];
        assert!(is_err_matching(snap(nodes).validate(), |e| matches!(
            e,
            AgentTreeError::EmptyWaiting(_)
        )));
    }

    #[test]
    fn validate_rejects_unsupported_schema() {
        let mut s = snap(valid_nodes());
        s.schema_version = 99;
        assert_eq!(s.validate(), Err(AgentTreeError::UnsupportedSchema(99)));
    }

    fn wide_tree() -> Vec<AgentTreeNode> {
        // Input deliberately not in pre-order.
        vec![
            node("root", None, 0, AgentActivity::Working),
            node("a", Some("root"), 1, AgentActivity::Working),
            node("b", Some("root"), 1, AgentActivity::Working),
            node("b1", Some("b"), 2, AgentActivity::Working),
            node("a1", Some("a"), 2, AgentActivity::Working),
            node("a2", Some("a"), 2, AgentActivity::Working),
        ]
    }

    #[test]
    fn bounded_orders_preorder_and_keeps_connected_prefix() -> TestResult {
        let s = AgentTreeSnapshot::bounded(ts(), "root".to_owned(), wide_tree(), 4);
        let ids: Vec<&str> = s.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["root", "a", "a1", "a2"]);
        assert!(s.truncated);
        assert_eq!(s.omitted, 2);
        s.validate().map_err(ctx("truncated snapshot"))?;
        Ok(())
    }

    #[test]
    fn bounded_without_truncation_and_with_unreachable_nodes() {
        let s = AgentTreeSnapshot::bounded(ts(), "root".to_owned(), wide_tree(), 100);
        assert!(!s.truncated);
        assert_eq!(s.omitted, 0);
        assert_eq!(s.nodes.len(), 6);
        let mut nodes = wide_tree();
        nodes.push(node("lost", Some("ghost"), 1, AgentActivity::Idle));
        let s = AgentTreeSnapshot::bounded(ts(), "root".to_owned(), nodes, 100);
        assert_eq!(s.nodes.len(), 6);
        assert_eq!(s.omitted, 1);
        assert!(s.truncated);
    }

    #[test]
    fn bounded_always_keeps_root() {
        let s = AgentTreeSnapshot::bounded(ts(), "root".to_owned(), wide_tree(), 0);
        assert_eq!(s.nodes.len(), 1);
        assert_eq!(s.nodes[0].id, "root");
        assert_eq!(s.omitted, 5);
    }

    #[test]
    fn bound_text_respects_char_boundaries() {
        assert_eq!(bound_text("short", 10), "short");
        assert_eq!(bound_text("abcdef", 6), "abcdef");
        assert_eq!(bound_text("abcdefg", 6), "abcde…");
        let cut = bound_text("äöü😀日本語テキスト", 5);
        assert_eq!(cut, "äöü😀…");
        assert_eq!(cut.chars().count(), 5);
        assert_eq!(bound_text("abc", 0), "");
    }

    #[test]
    fn bounded_caps_free_text_fields() {
        let long = "日".repeat(MAX_TEXT_CHARS + 50);
        let mut nodes = wide_tree();
        nodes[0].task = Some(long.clone());
        nodes[0].last_milestone = Some(long.clone());
        nodes[1].activity = AgentActivity::Failed { reason: long };
        let s = AgentTreeSnapshot::bounded(ts(), "root".to_owned(), nodes, 100);
        assert_eq!(
            s.nodes[0].task.as_deref().map(|t| t.chars().count()),
            Some(MAX_TEXT_CHARS)
        );
        assert!(
            s.nodes[0]
                .last_milestone
                .as_deref()
                .is_some_and(|t| t.ends_with('…'))
        );
        assert!(matches!(
            &s.nodes[1].activity,
            AgentActivity::Failed { reason } if reason.chars().count() == MAX_TEXT_CHARS
        ));
    }

    fn fact(id: &str, parent: Option<&str>, own: bool) -> NodeFacts {
        NodeFacts {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            own_turn_active: own,
            terminal: None,
            detached: false,
        }
    }

    fn detached(mut f: NodeFacts) -> NodeFacts {
        f.detached = true;
        f
    }

    fn act(out: &[(String, AgentActivity)], id: &str) -> Result<AgentActivity, TestError> {
        out.iter()
            .find(|(i, _)| i == id)
            .map(|(_, a)| a.clone())
            .ok_or(TestError::Missing("derived activity"))
    }

    #[test]
    fn derive_no_children_is_idle_or_working() -> TestResult {
        let out = derive_activity(&[fact("r", None, false), fact("s", None, true)]);
        assert_eq!(act(&out, "r")?, AgentActivity::Idle);
        assert_eq!(act(&out, "s")?, AgentActivity::Working);
        Ok(())
    }

    #[test]
    fn derive_working_child_prevents_waiting() -> TestResult {
        let out = derive_activity(&[fact("r", None, false), fact("c", Some("r"), true)]);
        assert_eq!(act(&out, "r")?, AgentActivity::Working);
        Ok(())
    }

    #[test]
    fn derive_three_levels_all_waiting() -> TestResult {
        let out = derive_activity(&[
            fact("r", None, false),
            fact("a", Some("r"), false),
            fact("b", Some("r"), false),
            fact("a1", Some("a"), false),
            fact("b1", Some("b"), false),
            detached(fact("a1x", Some("a1"), true)),
            detached(fact("b1x", Some("b1"), true)),
        ]);
        assert_eq!(act(&out, "a1")?, waiting(&["a1x"]));
        assert_eq!(act(&out, "a")?, waiting(&["a1"]));
        assert_eq!(act(&out, "r")?, waiting(&["a", "b"]));
        Ok(())
    }

    #[test]
    fn derive_working_grandchild_propagates_up() -> TestResult {
        let out = derive_activity(&[
            fact("r", None, false),
            fact("a", Some("r"), false),
            fact("a1", Some("a"), true),
        ]);
        assert_eq!(act(&out, "a")?, AgentActivity::Working);
        assert_eq!(act(&out, "r")?, AgentActivity::Working);
        Ok(())
    }

    #[test]
    fn derive_mixed_detached_and_foreground() -> TestResult {
        let bg = detached(fact("bg", Some("r"), true));
        let out = derive_activity(&[fact("r", None, false), bg.clone()]);
        assert_eq!(act(&out, "r")?, waiting(&["bg"]));
        let out = derive_activity(&[fact("r", None, false), bg, fact("fg", Some("r"), true)]);
        assert_eq!(act(&out, "r")?, AgentActivity::Working);
        Ok(())
    }

    #[test]
    fn derive_idle_foreground_child_gives_idle_parent() -> TestResult {
        let out = derive_activity(&[fact("r", None, false), fact("c", Some("r"), false)]);
        assert_eq!(act(&out, "r")?, AgentActivity::Idle);
        Ok(())
    }

    #[test]
    fn derive_terminal_passthrough_and_ignored_for_liveness() -> TestResult {
        let mut done = fact("done", Some("r"), false);
        done.terminal = Some(AgentTerminal::Completed);
        let mut bad = fact("bad", Some("r"), true);
        bad.terminal = Some(AgentTerminal::Failed("boom".to_owned()));
        let mut gone = fact("gone", Some("r"), false);
        gone.terminal = Some(AgentTerminal::Cancelled);
        let out = derive_activity(&[fact("r", None, false), done, bad, gone]);
        assert_eq!(act(&out, "done")?, AgentActivity::Completed);
        assert_eq!(
            act(&out, "bad")?,
            AgentActivity::Failed {
                reason: "boom".to_owned()
            }
        );
        assert_eq!(act(&out, "gone")?, AgentActivity::Cancelled);
        // Only terminal children: the parent has no live children.
        assert_eq!(act(&out, "r")?, AgentActivity::Idle);
        Ok(())
    }

    #[test]
    fn derive_survives_parent_cycle() {
        let out = derive_activity(&[fact("x", Some("y"), false), fact("y", Some("x"), false)]);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn derived_activity_validates_in_a_snapshot() -> TestResult {
        let facts = [
            fact("root", None, false),
            fact("a", Some("root"), false),
            detached(fact("a1", Some("a"), true)),
        ];
        let derived = derive_activity(&facts);
        let nodes = vec![
            node("root", None, 0, act(&derived, "root")?),
            node("a", Some("root"), 1, act(&derived, "a")?),
            bg(node("a1", Some("a"), 2, act(&derived, "a1")?)),
        ];
        snap(nodes).validate().map_err(ctx("derived snapshot"))
    }

    fn render_fixture() -> AgentTreeSnapshot {
        let mut root = node("rootsession1", None, 0, waiting(&["alpha000", "beta0000"]));
        root.role = "uia".to_owned();
        let mut a = node("alpha000", Some("rootsession1"), 1, AgentActivity::Working);
        a.role = "coder".to_owned();
        a.last_milestone = Some("editing main.rs".to_owned());
        let mut a1 = node("alpha111", Some("alpha000"), 2, AgentActivity::Completed);
        a1.role = "tester".to_owned();
        a1.kind = AgentRunKind::Background;
        let failed = AgentActivity::Failed {
            reason: "out of budget".to_owned(),
        };
        let mut b = node("beta0000", Some("rootsession1"), 1, failed);
        b.role = "reviewer".to_owned();
        b.kind = AgentRunKind::Durable;
        let mut s = snap(vec![root, a, a1, b]);
        s.root = "rootsession1".to_owned();
        s
    }

    #[test]
    fn render_text_golden() {
        let expected = "\
⏸ uia rootsess [foreground] waiting on 2
├─ ⏳ coder alpha000 [foreground] - editing main.rs
│  └─ ✅ tester alpha111 [background]
└─ ❌ reviewer beta0000 [durable] failed: out of budget
";
        assert_eq!(render_tree_text(&render_fixture()), expected);
    }

    #[test]
    fn render_ascii_golden_with_truncation_line() {
        let mut s = render_fixture();
        s.truncated = true;
        s.omitted = 3;
        let expected = "\
[~] uia rootsess [foreground] waiting on 2
|- [*] coder alpha000 [foreground] - editing main.rs
|  `- [+] tester alpha111 [background]
`- [!] reviewer beta0000 [durable] failed: out of budget
... 3 more agents not shown
";
        let out = render_tree_ascii(&s);
        assert_eq!(out, expected);
        assert!(out.is_ascii());
        assert!(render_tree_text(&s).ends_with("… 3 more agents not shown\n"));
    }

    #[test]
    fn render_flattens_and_bounds_milestone() {
        let mut s = snap(vec![node("root", None, 0, AgentActivity::Working)]);
        s.nodes[0].last_milestone = Some(format!("line1\nline2 {}", "ä".repeat(100)));
        let out = render_tree_text(&s);
        assert_eq!(out.lines().count(), 1);
        let milestone = out.rsplit(" - ").next().unwrap_or_default().trim_end();
        assert_eq!(milestone.chars().count(), RENDER_MILESTONE_CHARS);
    }

    #[test]
    fn serde_round_trip() -> TestResult {
        let mut s = render_fixture();
        s.nodes[1].started_at = Some(ts());
        s.nodes[1].tokens = Some(1234);
        s.nodes[1].tool_calls = Some(7);
        s.nodes[1].model = Some("m".to_owned());
        let json = serde_json::to_string(&s).map_err(ctx("serialize"))?;
        let back: AgentTreeSnapshot = serde_json::from_str(&json).map_err(ctx("deserialize"))?;
        assert_eq!(back, s);
        assert!(json.contains("\"state\":\"waiting_on_children\""));
        assert!(json.contains("\"kind\":\"durable\""));
        Ok(())
    }

    #[test]
    fn serde_rejects_unknown_fields() -> TestResult {
        let s = snap(valid_nodes());
        let mut value = serde_json::to_value(&s).map_err(ctx("to_value"))?;
        value["surprise"] = serde_json::json!(1);
        assert!(serde_json::from_value::<AgentTreeSnapshot>(value).is_err());
        let mut value = serde_json::to_value(&s).map_err(ctx("to_value"))?;
        value["nodes"][0]["surprise"] = serde_json::json!(1);
        assert!(serde_json::from_value::<AgentTreeSnapshot>(value).is_err());
        let activity = serde_json::json!({"state": "failed", "reason": "x", "extra": 1});
        assert!(serde_json::from_value::<AgentActivity>(activity).is_err());
        Ok(())
    }

    fn agent(id: &str, parent: Option<&str>) -> GraphAgent {
        GraphAgent {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            role: format!("role-{id}"),
            kind: AgentRunKind::Foreground,
            own_turn_active: false,
            terminal: None,
            task: None,
            started_at: None,
            job_work_id: None,
            last_milestone: None,
            tokens: None,
            tool_calls: Some(0),
            model: None,
        }
    }

    fn job(id: &str) -> JobRow {
        JobRow {
            work_id: id.to_owned(),
            kind: "agent".to_owned(),
            state: "running".to_owned(),
            title: "Write tests".to_owned(),
            summary: None,
            session_id: Some("root".to_owned()),
            submitted_ms: 1,
            started_ms: Some(2),
            finished_ms: None,
            duration_ms: Some(3),
            attempts: 1,
            can_cancel: true,
            lease: None,
            can_retry: false,
        }
    }

    fn graph(
        agents: Vec<GraphAgent>,
        jobs: Option<(Vec<JobRow>, bool)>,
    ) -> Result<AgentGraph, TestError> {
        AgentGraph::build(ts(), agent("root", None), agents, jobs).map_err(ctx("graph"))
    }

    fn asked(after: Option<&str>) -> AgentGraphParams {
        AgentGraphParams {
            session_id: SessionId::from_str("root"),
            after: after.map(str::to_owned),
        }
    }

    fn tree_of(graph: &AgentGraph) -> Result<&AgentTreeSnapshot, TestError> {
        graph.tree.as_ref().ok_or(TestError::Missing("tree"))
    }

    fn places(nodes: &[AgentTreeNode]) -> Vec<(&str, u32)> {
        nodes
            .iter()
            .map(|node| (node.id.as_str(), node.depth))
            .collect()
    }

    #[test]
    fn graph_places_children_and_keeps_orphans_apart() -> TestResult {
        let built = graph(
            vec![
                agent("leaf", Some("child")),
                agent("child", Some("root")),
                agent("lost", Some("ghost")),
                agent("lost-child", Some("lost")),
                agent("nobody", None),
                agent("ring-a", Some("ring-b")),
                agent("ring-b", Some("ring-a")),
                agent("ring-child", Some("ring-b")),
                agent("self", Some("self")),
                agent("root", Some("ghost")),
                agent("child", Some("ghost")),
                agent("", Some("root")),
            ],
            None,
        )?;
        let tree = tree_of(&built)?;
        assert_eq!(
            places(&tree.nodes),
            [("root", 0), ("child", 1), ("leaf", 2)]
        );
        assert!(!tree.truncated);
        assert_eq!(
            places(&built.orphans),
            [
                ("lost", 0),
                ("lost-child", 1),
                ("nobody", 0),
                ("ring-a", 0),
                ("ring-b", 0),
                ("ring-child", 1),
                ("self", 0),
            ]
        );
        assert_eq!(built.orphans[0].parent.as_deref(), Some("ghost"));
        assert_eq!(built.orphans_omitted, 0);
        built.validate(&asked(None)).map_err(ctx("graph"))?;
        Ok(())
    }

    #[test]
    fn graph_bounds_agents_orphans_and_jobs_and_says_so() -> TestResult {
        let mut agents: Vec<GraphAgent> = (0..MAX_GRAPH_NODES + 10)
            .map(|at| agent(&format!("a{at:03}"), Some("root")))
            .collect();
        agents[0].terminal = Some(AgentTerminal::Completed);
        agents.extend(
            (0..MAX_GRAPH_ORPHANS + 2).map(|at| agent(&format!("o{at:03}"), Some("ghost"))),
        );
        let rows = (0..=MAX_OVERVIEW_ROWS)
            .map(|at| job(&format!("job-{at}")))
            .collect();
        let built = graph(agents, Some((rows, false)))?;
        let tree = tree_of(&built)?;
        assert_eq!(tree.nodes.len(), MAX_GRAPH_NODES);
        assert_eq!((tree.truncated, tree.omitted), (true, 11));
        assert!(tree.nodes.iter().all(|node| node.id != "a000"));
        assert_eq!(built.orphans.len(), MAX_GRAPH_ORPHANS);
        assert_eq!(built.orphans_omitted, 2);
        assert_eq!(
            built.jobs.as_ref().map(Vec::len),
            Some(MAX_OVERVIEW_ROWS as usize)
        );
        assert!(built.jobs_truncated);
        built.validate(&asked(None)).map_err(ctx("graph"))?;
        Ok(())
    }

    #[test]
    fn an_agent_of_unknown_kind_may_block_its_parent() -> TestResult {
        let mut child = agent("child", Some("root"));
        child.own_turn_active = true;
        for (kind, activity) in [
            (AgentRunKind::Unknown, AgentActivity::Working),
            (AgentRunKind::Durable, waiting(&["child"])),
        ] {
            child.kind = kind;
            let built = graph(vec![child.clone()], None)?;
            assert_eq!(tree_of(&built)?.nodes[0].activity, activity);
            built.validate(&asked(None)).map_err(ctx("graph"))?;
        }
        Ok(())
    }

    #[test]
    fn the_revision_follows_the_content_only() -> TestResult {
        let agents = vec![agent("b", Some("root")), agent("a", Some("root"))];
        let first = graph(agents.clone(), Some((vec![job("job")], false)))?;
        let mut later = job("job");
        later.duration_ms = Some(9_000);
        let again = AgentGraph::build(
            jiff::Timestamp::constant(1_700_000_009, 0),
            agent("root", None),
            agents.iter().rev().cloned().collect(),
            Some((vec![later.clone()], false)),
        )
        .map_err(ctx("graph"))?;
        assert_ne!(again.checked_at, first.checked_at);
        assert_eq!(again.revision, first.revision);

        later.state = "succeeded".to_owned();
        let changed = graph(agents.clone(), Some((vec![later], false)))?;
        assert_ne!(changed.revision, first.revision);
        // No jobs and unknown jobs are two different answers.
        let none = graph(agents.clone(), Some((Vec::new(), false)))?;
        let unknown = graph(agents, None)?;
        assert_ne!(none.revision, unknown.revision);
        Ok(())
    }

    #[test]
    fn a_known_revision_is_answered_without_content() -> TestResult {
        let built = graph(vec![agent("child", Some("root"))], Some((vec![], false)))?;
        let revision = built.revision.clone();
        assert_eq!(built.clone().since(None), built);
        assert_eq!(built.clone().since(Some("other")), built);
        let same = built.since(Some(&revision));
        assert!(same.unchanged && same.tree.is_none() && same.jobs.is_none());
        assert_eq!(same.revision, revision);
        same.validate(&asked(Some(&revision)))
            .map_err(ctx("unchanged"))?;
        assert!(same.validate(&asked(None)).is_err());
        assert!(same.validate(&asked(Some("other"))).is_err());
        Ok(())
    }

    #[test]
    fn a_graph_of_another_session_or_with_a_placed_orphan_is_refused() -> TestResult {
        let good = graph(
            vec![agent("child", Some("root")), agent("lost", Some("ghost"))],
            None,
        )?;
        good.validate(&asked(None)).map_err(ctx("graph"))?;
        let foreign = AgentGraphParams {
            session_id: SessionId::from_str("other"),
            after: None,
        };
        assert_eq!(
            good.validate(&foreign),
            Err(AgentGraphError::Invalid("root"))
        );
        let mut placed = good.clone();
        placed.orphans[0].parent = Some("child".to_owned());
        assert!(placed.validate(&asked(None)).is_err());
        let mut twice = good.clone();
        twice.orphans[0].id = "child".to_owned();
        assert!(twice.validate(&asked(None)).is_err());
        let mut empty = good;
        empty.tree = None;
        assert!(empty.validate(&asked(None)).is_err());
        Ok(())
    }

    #[test]
    fn a_graph_without_optional_fields_keeps_its_jobs_unknown() -> TestResult {
        let built = graph(Vec::new(), None)?;
        let wire = serde_json::json!({
            "revision": built.revision,
            "checked_at": built.checked_at,
            "tree": built.tree,
            "from_a_newer_host": true,
        });
        let read: AgentGraph = serde_json::from_value(wire).map_err(ctx("deserialize"))?;
        assert_eq!(read, built);
        assert_eq!(read.jobs, None);
        let params = serde_json::json!({"session_id": "root", "other": 1});
        assert!(serde_json::from_value::<AgentGraphParams>(params).is_err());
        Ok(())
    }
}
