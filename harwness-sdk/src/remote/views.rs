//! Display-only reads on the already connected session port.
//! Each call performs its own host-side admission. There is no local fallback,
//! management command, plan-store lookup or job/approval authority here.

use std::collections::{HashMap, HashSet};

use harw_protocol::agent_tree::{AgentActivity, AgentGraph, AgentGraphParams, AgentTreeNode};
use harw_protocol::project_memory::ProjectMemoryState;
use harw_protocol::session_projection::displayable_id;
use harw_protocol::session_wire::{
    AgentsListParams, AgentsListResult, DEFAULT_PAGE_LIMIT, HelloAck, JobRow, MANAGE_WIRE_MINOR,
    MAX_OVERVIEW_ROWS, PROJECTS_WIRE_MINOR, PageParams, ProjectsParams, SessionRowPurpose,
    ShareMode, features,
};
use harw_session_client::hosted_state_word;

use super::{RemoteHarwness, session_error};
use crate::remote_error::call_error;
use crate::{RemoteCallErrorKind, RemoteSessionRef, RemoteSource, Result, SdkError, SessionId};

#[derive(Clone, Copy)]
pub(super) struct ViewGrants {
    projects: bool,
    agents: bool,
    /// The host serves the graph itself. Only together with `agents`.
    graph: bool,
}

impl ViewGrants {
    pub(super) fn negotiated(requested: bool, ack: &HelloAck) -> Self {
        let granted = |minor, feature: &str| {
            requested
                && ack.granted.observe
                && ack.wire_minor >= minor
                && ack.features.iter().any(|name| name == feature)
        };
        let agents = granted(MANAGE_WIRE_MINOR, features::OVERVIEW);
        Self {
            projects: granted(PROJECTS_WIRE_MINOR, features::PROJECTS),
            agents,
            graph: agents && granted(MANAGE_WIRE_MINOR, features::AGENT_GRAPH_V1),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Listing {
    Workspaces,
    Sessions,
}

/// Continuation for one listing on its original connection. The opaque
/// host token may contain identifying information and is never formatted.
#[derive(Clone)]
pub struct ObservationCursorV1 {
    source: RemoteSource,
    listing: Listing,
    token: String,
}

impl Listing {
    fn resume(
        self,
        source: &RemoteSource,
        cursor: Option<&ObservationCursorV1>,
    ) -> Result<Option<String>> {
        match cursor {
            None => Ok(None),
            Some(cursor) if &cursor.source != source => Err(SdkError::ForeignSessionSource),
            Some(cursor) if cursor.listing != self => {
                Err(SdkError::invalid("cursor", "wrong observation listing"))
            }
            Some(cursor) => Ok(Some(cursor.token.clone())),
        }
    }

    fn page<T>(
        self,
        source: &RemoteSource,
        requested: Option<&ObservationCursorV1>,
        rows: Vec<T>,
        next: Option<String>,
    ) -> Result<ObservationPageV1<T>> {
        if rows.len() > DEFAULT_PAGE_LIMIT as usize
            || next.as_ref().is_some_and(|token| {
                token.is_empty()
                    || token.len() > 4096
                    || requested.is_some_and(|last| last.token == *token)
            })
        {
            return Err(invalid_reply());
        }
        Ok(ObservationPageV1 {
            source: source.clone(),
            rows,
            next_cursor: next.map(|token| ObservationCursorV1 {
                source: source.clone(),
                listing: self,
                token,
            }),
        })
    }
}

/// One authorized page. Scope keys by this exact source and discard results
/// on disconnect. Separate pages do not imply an atomic snapshot.
#[derive(Clone)]
#[non_exhaustive]
pub struct ObservationPageV1<T> {
    /// Originating client scope.
    pub source: RemoteSource,
    /// Host order, without local sorting or joins.
    pub rows: Vec<T>,
    /// Continue with the same method and source. None ends this listing.
    pub next_cursor: Option<ObservationCursorV1>,
}

/// Memory state of a project as the host verified it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProjectMemoryStateV1 {
    /// Normal memory, no separate part.
    Ordinary,
    /// Own memory, separate from general memory and other projects.
    Isolated,
    /// The folder no longer matches the project. The owner must decide.
    Locked,
    /// The deletion of the separate memory has started.
    Deleting,
    /// The separate memory was deleted.
    Deleted,
    /// Not verifiable right now. Never a reason to assume normal memory.
    Unavailable,
    /// A state outside this SDK's vocabulary.
    Unknown,
}

impl ProjectMemoryStateV1 {
    pub(super) fn from_wire(state: ProjectMemoryState) -> Self {
        match state {
            ProjectMemoryState::Ordinary => Self::Ordinary,
            ProjectMemoryState::Isolated => Self::Isolated,
            ProjectMemoryState::Locked => Self::Locked,
            ProjectMemoryState::Deleting => Self::Deleting,
            ProjectMemoryState::Deleted => Self::Deleted,
            ProjectMemoryState::Unavailable => Self::Unavailable,
            ProjectMemoryState::Unknown => Self::Unknown,
        }
    }
}

/// Project metadata. The host does not grant filesystem access in this view.
#[derive(Clone)]
#[non_exhaustive]
pub struct WorkspaceV1 {
    /// Opaque project key. The empty key groups sessions without a project.
    pub key: String,
    /// Untrusted display label, never a path for local operations.
    pub label: String,
    /// Number of sessions in the host index.
    pub session_count: u32,
    /// Active sessions reported by the host.
    pub active_count: u32,
    /// Original timestamp including fractional seconds, in RFC 3339.
    pub last_activity: String,
    /// Memory state of the project. None: the host makes no statement; never
    /// read it as ordinary.
    pub memory: Option<ProjectMemoryStateV1>,
}

/// A normal session row from an authorized page. No system or dream request
/// flags, transcript preview, holder or control rights are projected.
#[derive(Clone)]
#[non_exhaustive]
pub struct SessionRowV1 {
    /// Session reference bound to this connection.
    pub session: RemoteSessionRef,
    /// Original workspace binding when reported by the host.
    pub workspace_key: Option<String>,
    /// Optional display title.
    pub title: Option<String>,
    /// Hosted lifecycle state, or "unknown" for newer states.
    pub state: String,
    /// Original timestamp including fractional seconds, in RFC 3339.
    pub updated_at: String,
    /// Number of turns if known.
    pub turns: Option<u64>,
    /// Memory state of the session. None: the host makes no statement; never
    /// read it as ordinary.
    pub memory: Option<ProjectMemoryStateV1>,
}

/// Session-scoped graph of admitted agents. Agents may leave between reads.
/// Missing parents are not synthesized. An older host reports neither a
/// revision nor jobs, orphans or what it left out.
#[derive(Clone)]
#[non_exhaustive]
pub struct AgentGraphV1 {
    /// Hosted root and originating connection.
    pub root: RemoteSessionRef,
    /// Observed nodes for this root only, without the root itself.
    pub agents: Vec<AgentNodeV1>,
    /// Changes with the content of the graph. None: an older host.
    pub revision: Option<String>,
    /// Agents the host left out because of its bounds. An older host does not
    /// say so and is reported as 0.
    pub omitted: u32,
    /// Agents whose parent the host does not know, and their descendants. An
    /// older host lists them in `agents`.
    pub orphans: Vec<AgentNodeV1>,
    /// Jobs of the session, active ones first. None: unknown, never "no jobs".
    pub jobs: Option<Vec<AgentJobV1>>,
    /// The session may have more jobs than listed.
    pub jobs_truncated: bool,
}

/// A child admission without any stop capability or private transcript.
#[derive(Clone)]
#[non_exhaustive]
pub struct AgentNodeV1 {
    /// Child session ID.
    pub id: SessionId,
    /// Direct parent when the host identified it.
    pub parent: Option<SessionId>,
    /// Untrusted display name of the role.
    pub role: String,
    /// Host lifecycle state.
    pub state: String,
    /// Admission time in Unix milliseconds, as reported. 0 unless `start_known`.
    pub started_ms: u64,
    /// Number of tool calls observed. 0 unless `tool_calls_known`.
    pub tool_calls: u32,
    /// Tokens used so far. None: unknown.
    pub tokens: Option<u64>,
    /// Job that runs this agent. None: no job, or none is known.
    pub job_id: Option<String>,
    /// Whether the host knows the admission time.
    pub start_known: bool,
    /// Whether the host counts the tool calls of this agent.
    pub tool_calls_known: bool,
}

/// A job of the session, without its input, output or any control right.
#[derive(Clone)]
#[non_exhaustive]
pub struct AgentJobV1 {
    /// Opaque job ID.
    pub id: String,
    /// Host name of the kind of job.
    pub kind: String,
    /// Host lifecycle state.
    pub state: String,
    /// Untrusted display title.
    pub title: String,
    /// Submission time in Unix milliseconds.
    pub submitted_ms: u64,
    /// Start in Unix milliseconds, if known.
    pub started_ms: Option<u64>,
    /// End in Unix milliseconds, if it ended.
    pub finished_ms: Option<u64>,
}

fn invalid_reply() -> SdkError {
    SdkError::RemoteCall(RemoteCallErrorKind::Protocol)
}

fn require_view(granted: bool) -> Result<()> {
    if !granted {
        return Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied));
    }
    Ok(())
}

impl RemoteHarwness {
    /// Read shared workspace metadata. Returns None when sharing is off.
    ///
    /// # Errors
    /// Requires explicit session views, the projects feature, observation
    /// and a matching continuation. Host denials are propagated.
    pub async fn workspace_page_v1(
        &self,
        cursor: Option<&ObservationCursorV1>,
    ) -> Result<Option<ObservationPageV1<WorkspaceV1>>> {
        require_view(self.views.projects)?;
        let listing = Listing::Workspaces;
        let reply = self
            .port()
            .projects(ProjectsParams {
                limit: Some(DEFAULT_PAGE_LIMIT),
                cursor: listing.resume(&self.origin, cursor)?,
                ..Default::default()
            })
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        if reply.share.mode == ShareMode::Off {
            return if reply.projects.is_empty() && reply.next_cursor.is_none() {
                Ok(None)
            } else {
                Err(invalid_reply())
            };
        }
        let mut keys = HashSet::new();
        if reply.projects.len() > DEFAULT_PAGE_LIMIT as usize
            || reply
                .projects
                .iter()
                .any(|row| !keys.insert(&row.project_key))
        {
            return Err(invalid_reply());
        }
        let rows = reply
            .projects
            .into_iter()
            .map(|row| WorkspaceV1 {
                key: row.project_key,
                label: row.label,
                session_count: row.session_count,
                active_count: row.active_count,
                last_activity: row.last_activity.to_string(),
                memory: row
                    .memory
                    .map(|memory| ProjectMemoryStateV1::from_wire(memory.state)),
            })
            .collect();
        listing
            .page(&self.origin, cursor, rows, reply.next_cursor)
            .map(Some)
    }

    /// Page through visible, non-archived conversation metadata.
    ///
    /// # Errors
    /// Requires the projects feature and observation on this connection.
    /// Fails on mismatched continuations, repeated identities or system rows.
    pub async fn session_page_v1(
        &self,
        cursor: Option<&ObservationCursorV1>,
    ) -> Result<ObservationPageV1<SessionRowV1>> {
        require_view(self.views.projects)?;
        let listing = Listing::Sessions;
        let reply = self
            .port()
            .page(PageParams {
                limit: Some(DEFAULT_PAGE_LIMIT),
                cursor: listing.resume(&self.origin, cursor)?,
                ..Default::default()
            })
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        let mut ids = HashSet::new();
        if reply.sessions.len() > DEFAULT_PAGE_LIMIT as usize
            || reply.sessions.iter().any(|row| {
                row.purpose != SessionRowPurpose::Unknown
                    || !displayable_id(row.session_id.as_str())
                    || !ids.insert(&row.session_id)
            })
        {
            return Err(invalid_reply());
        }
        let rows = reply
            .sessions
            .into_iter()
            .map(|row| SessionRowV1 {
                session: self.session_ref(&row.session_id),
                workspace_key: row.project_key,
                title: row.title,
                state: hosted_state_word(&row.state).to_owned(),
                updated_at: row.updated_at.to_string(),
                turns: row.turns,
                memory: row
                    .memory
                    .map(|memory| ProjectMemoryStateV1::from_wire(memory.state)),
            })
            .collect();
        listing.page(&self.origin, cursor, rows, reply.next_cursor)
    }

    /// Observe child agents for a single source-bound root session. This
    /// reads the graph of the host once. For an older host it uses agents.list
    /// once instead and discards the agent catalog and other roots. A denied
    /// or failed read is never repeated in the other form.
    ///
    /// # Errors
    /// Rejects foreign roots before dispatch, missing observation rights,
    /// duplicate IDs and cyclic parent relationships.
    pub async fn agent_graph_v1(&self, root: &RemoteSessionRef) -> Result<AgentGraphV1> {
        if root.source() != self.source() {
            return Err(SdkError::ForeignSessionSource);
        }
        require_view(self.views.agents)?;
        if self.views.graph {
            let params = AgentGraphParams {
                session_id: root.id().to_core()?,
                after: None,
            };
            let graph = self
                .port()
                .agent_graph(params.clone())
                .await
                .map_err(|error| call_error(&self.origin, error, session_error))?;
            return served_graph(root, &params, graph);
        }
        let reply = self
            .port()
            .agents_list(AgentsListParams::default())
            .await
            .map_err(|error| call_error(&self.origin, error, session_error))?;
        agent_graph(root, reply)
    }
}

fn served_graph(
    root: &RemoteSessionRef,
    params: &AgentGraphParams,
    graph: AgentGraph,
) -> Result<AgentGraphV1> {
    let root_id = root.id().as_str();
    if !displayable_id(root_id) || graph.validate(params).is_err() {
        return Err(invalid_reply());
    }
    let tree = graph.tree.ok_or_else(invalid_reply)?;
    let agents = tree
        .nodes
        .into_iter()
        .filter(|node| node.id != root_id)
        .map(served_node)
        .collect::<Result<_>>()?;
    Ok(AgentGraphV1 {
        root: root.clone(),
        agents,
        revision: Some(graph.revision),
        omitted: u32::try_from(tree.omitted)
            .unwrap_or(u32::MAX)
            .saturating_add(graph.orphans_omitted),
        orphans: graph
            .orphans
            .into_iter()
            .map(served_node)
            .collect::<Result<_>>()?,
        jobs: graph
            .jobs
            .map(|rows| rows.into_iter().map(served_job).collect()),
        jobs_truncated: graph.jobs_truncated,
    })
}

fn served_node(node: AgentTreeNode) -> Result<AgentNodeV1> {
    if !displayable_id(&node.id) || node.parent.as_ref().is_some_and(|id| !displayable_id(id)) {
        return Err(invalid_reply());
    }
    let started_ms = node
        .started_at
        .and_then(|at| u64::try_from(at.as_millisecond()).ok());
    Ok(AgentNodeV1 {
        id: SessionId::new(node.id)?,
        parent: node.parent.map(SessionId::new).transpose()?,
        role: node.role,
        state: activity_word(&node.activity).to_owned(),
        started_ms: started_ms.unwrap_or_default(),
        tool_calls: node.tool_calls.unwrap_or_default(),
        tokens: node.tokens,
        job_id: node.job_work_id,
        start_known: started_ms.is_some(),
        tool_calls_known: node.tool_calls.is_some(),
    })
}

/// The words agents.list uses, plus "cancelled".
fn activity_word(activity: &AgentActivity) -> &'static str {
    match activity {
        AgentActivity::Working => "running",
        AgentActivity::WaitingOnChildren { .. } | AgentActivity::Idle => "waiting",
        AgentActivity::Completed => "done",
        AgentActivity::Failed { .. } => "failed",
        AgentActivity::Cancelled => "cancelled",
    }
}

fn served_job(row: JobRow) -> AgentJobV1 {
    AgentJobV1 {
        id: row.work_id,
        kind: row.kind,
        state: row.state,
        title: row.title,
        submitted_ms: row.submitted_ms,
        started_ms: row.started_ms,
        finished_ms: row.finished_ms,
    }
}

fn agent_graph(root: &RemoteSessionRef, reply: AgentsListResult) -> Result<AgentGraphV1> {
    let root_id = root.id().as_str();
    if !displayable_id(root_id) {
        return Err(invalid_reply());
    }
    let mut agents = Vec::new();
    for row in reply
        .running
        .into_iter()
        .filter(|row| row.session_id.as_str() == root_id)
    {
        if agents.len() >= MAX_OVERVIEW_ROWS as usize
            || !displayable_id(&row.agent_id)
            || row.agent_id == root_id
            || row.parent.as_ref().is_some_and(|id| !displayable_id(id))
        {
            return Err(invalid_reply());
        }
        agents.push(AgentNodeV1 {
            id: SessionId::new(row.agent_id)?,
            parent: row.parent.map(SessionId::new).transpose()?,
            role: row.role,
            state: row.state,
            started_ms: row.started_ms,
            tool_calls: row.tool_calls,
            tokens: None,
            job_id: None,
            start_known: row.started_ms > 0,
            tool_calls_known: true,
        });
    }
    let parents: HashMap<_, _> = agents
        .iter()
        .map(|agent| (&agent.id, agent.parent.as_ref()))
        .collect();
    if parents.len() != agents.len() {
        return Err(invalid_reply());
    }
    for agent in &agents {
        let mut ancestor = agent.parent.as_ref();
        for _ in 0..agents.len() {
            let Some(parent) = ancestor else { break };
            ancestor = parents.get(parent).copied().flatten();
        }
        if ancestor.is_some() {
            return Err(invalid_reply());
        }
    }
    Ok(AgentGraphV1 {
        root: root.clone(),
        agents,
        revision: None,
        omitted: 0,
        orphans: Vec::new(),
        jobs: None,
        jobs_truncated: false,
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod graph_tests {
    use harw_protocol::agent_tree::{AgentRunKind, GraphAgent};
    use harw_protocol::session_wire::ClientCaps;

    use super::*;

    fn agent(id: &str, parent: Option<&str>) -> GraphAgent {
        GraphAgent {
            id: id.into(),
            parent: parent.map(str::to_owned),
            role: "worker".into(),
            kind: AgentRunKind::Foreground,
            own_turn_active: parent.is_some(),
            terminal: None,
            task: None,
            started_at: None,
            job_work_id: None,
            last_milestone: None,
            tokens: None,
            tool_calls: None,
            model: None,
        }
    }

    #[test]
    fn the_served_graph_needs_the_overview_and_its_own_feature() {
        let mut ack = HelloAck {
            wire_minor: MANAGE_WIRE_MINOR,
            features: vec![features::OVERVIEW.into(), features::AGENT_GRAPH_V1.into()],
            host_epoch: 1,
            granted: ClientCaps::ALL,
        };
        assert!(ViewGrants::negotiated(true, &ack).graph);
        assert!(!ViewGrants::negotiated(false, &ack).graph);
        ack.features = vec![features::AGENT_GRAPH_V1.into()];
        assert!(!ViewGrants::negotiated(true, &ack).graph);
        ack.features = vec![features::OVERVIEW.into()];
        let views = ViewGrants::negotiated(true, &ack);
        assert!(views.agents && !views.graph);
    }

    #[test]
    fn a_served_graph_leaves_the_root_out_and_keeps_unknown_values_apart() -> Result<()> {
        let root = RemoteSessionRef::new(SessionId::new("root")?, RemoteSource::local());
        let params = |id: &str| AgentGraphParams {
            session_id: harw_types::SessionId::from_str(id),
            after: None,
        };
        let agents = vec![agent("child", Some("root")), agent("lost", Some("ghost"))];
        let checked_at = serde_json::from_value("2026-12-22T00:00:00Z".into())
            .map_err(|_| invalid_reply())?;
        let served = AgentGraph::build(checked_at, agent("root", None), agents, None)
            .map_err(|_| invalid_reply())?;
        let graph = served_graph(&root, &params("root"), served.clone())?;
        assert_eq!(graph.revision.as_ref(), Some(&served.revision));
        assert!(graph.jobs.is_none() && graph.omitted == 0);
        let [child] = graph.agents.as_slice() else {
            return Err(invalid_reply());
        };
        assert_eq!(child.id.as_str(), "child");
        assert_eq!(child.parent.as_ref(), Some(root.id()));
        assert_eq!(child.state, "running");
        assert!(!child.start_known && !child.tool_calls_known);
        assert_eq!(graph.orphans.len(), 1);

        assert!(matches!(
            served_graph(&root, &params("other"), served),
            Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol))
        ));
        Ok(())
    }
}
