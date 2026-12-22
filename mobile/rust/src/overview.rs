//! Globale Jobs- und Agenten-Uebersicht (Wire-Feature `overview`): `jobs.*` und `agents.*` ohne offene Session.
//! Gilt fuer jede aktive Verbindung, Cloud-Gateway wie On-Device-Host; die Berechtigungen (observe/steer) und
//! die Mandantenpruefung liegen beim Host.

use harw_protocol::agent_tree::{AgentActivity, AgentGraph, AgentGraphParams, AgentTreeNode};
use harw_protocol::channel::{JobAction, JobProgress, JobView};
use harw_protocol::session_wire::{
    AgentDefinition, AgentSelectParams, AgentStopParams, AgentsListParams, AgentsListResult,
    JobDetail, JobHistoryEntry, JobRow, JobTargetParams, JobsListParams, JobsListResult,
    RunningAgent, SelectedAgent, features,
};
use harw_types::SessionId;

use crate::manage::{check_client_msg_id, check_target_id, run_result};
use crate::{ManageRunResult, MobileCore, MobileError};

const NO_OVERVIEW_DETAIL: &str =
    "Server kennt keine Jobs- und Agenten-Übersicht (Feature overview fehlt)";
const NO_AGENT_SELECT_DETAIL: &str =
    "Server kennt keine Agentenauswahl (Feature agent_select_v1 fehlt)";
const NO_AGENT_GRAPH_DETAIL: &str =
    "Server kennt keinen Agentenbaum (Feature agent_graph_v1 fehlt)";
/// Laengster Agentenname in Bytes, wie beim Host.
const MAX_AGENT_NAME_BYTES: usize = 200;

/// Ein dauerhafter Job des Profils.
#[derive(Clone, Debug, uniffi::Record)]
pub struct OverviewJob {
    pub work_id: String,
    pub kind: String,
    /// `queued|running|blocked|succeeded|failed|timed_out|cancelled`.
    pub state: String,
    pub title: String,
    pub summary: Option<String>,
    pub session_id: Option<String>,
    pub submitted_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub attempts: u32,
    pub can_cancel: bool,
    pub can_retry: bool,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct OverviewJobs {
    pub jobs: Vec<OverviewJob>,
    pub truncated: bool,
    /// Work of a project with its own memory could not be read. `None`: no statement.
    #[uniffi(default = None)]
    pub projects_unread: Option<bool>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct OverviewJobEvent {
    pub at_ms: u64,
    pub event: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct OverviewJobDetail {
    pub job: OverviewJob,
    /// Opaque, local selection for the exact displayed attempt. Never persist.
    pub control_observation: Option<String>,
    /// Some intermediate records changed since the preceding detail view.
    pub observed_gap: bool,
    pub spec_summary: String,
    pub history: Vec<OverviewJobEvent>,
    pub holder: Option<String>,
    pub output_tail: Option<String>,
}

/// Ein laufender Kind-Agent einer gehosteten Session.
#[derive(Clone, Debug, uniffi::Record)]
pub struct OverviewAgent {
    pub agent_id: String,
    pub session_id: String,
    pub parent: Option<String>,
    pub role: String,
    pub model: Option<String>,
    /// `running|waiting|done|failed`.
    pub state: String,
    pub current_tool: Option<String>,
    pub started_ms: u64,
    pub tool_calls: u32,
    pub can_stop: bool,
}

/// Ein Knoten im Agentenbaum eines Chats. Unbekannte Werte bleiben `None`, nie 0.
#[derive(Clone, Debug, uniffi::Record)]
pub struct OverviewGraphAgent {
    pub agent_id: String,
    pub parent: Option<String>,
    pub depth: u32,
    pub role: String,
    /// `running|waiting|done|failed|cancelled`.
    pub state: String,
    pub task: Option<String>,
    pub current_tool: Option<String>,
    pub started_ms: Option<u64>,
    pub tool_calls: Option<u32>,
    pub tokens: Option<u64>,
    pub model: Option<String>,
    pub job_id: Option<String>,
}

/// Agenten und Jobs eines Chats (`agents.graph`). Nur zum Anzeigen.
#[derive(Clone, Debug, uniffi::Record)]
pub struct OverviewAgentGraph {
    pub revision: String,
    /// Uhrzeit des Hosts bei diesem Lesen.
    pub checked_ms: u64,
    /// Inhalt wie bei der mitgeschickten Revision; die Listen sind dann leer.
    pub unchanged: bool,
    /// Der Baum in Vorordnung, die Wurzel zuerst.
    pub agents: Vec<OverviewGraphAgent>,
    /// Agenten ohne bekannten Elternteil, jeweils mit ihren Nachkommen.
    pub orphans: Vec<OverviewGraphAgent>,
    /// Nicht aufgefuehrte Agenten.
    pub omitted: u64,
    /// `None` = unbekannt, nie "keine".
    pub jobs: Option<Vec<OverviewJob>>,
    pub jobs_truncated: bool,
}

/// Eine startbare Agentendefinition (Bibliothek).
#[derive(Clone, Debug, uniffi::Record)]
pub struct OverviewAgentDef {
    pub name: String,
    pub role: String,
    pub description: Option<String>,
    pub model: Option<String>,
    /// `builtin` oder `custom`.
    pub source: String,
    pub read_only: bool,
    pub active: bool,
}

/// Der fuer eine Session gewaehlte Agent.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct OverviewSelectedAgent {
    pub session_id: String,
    pub agent: String,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct OverviewAgents {
    pub running: Vec<OverviewAgent>,
    pub library: Vec<OverviewAgentDef>,
    /// Namen, die `agents_select_on_link` annimmt, der beste zuerst. Leer ohne `agent_select_v1`.
    #[uniffi(default = [])]
    pub startable: Vec<String>,
    /// Sessions mit gewaehltem Agenten; alle anderen nutzen den Standardagenten.
    #[uniffi(default = [])]
    pub selected: Vec<OverviewSelectedAgent>,
}

impl From<JobRow> for OverviewJob {
    fn from(row: JobRow) -> Self {
        Self {
            work_id: row.work_id,
            kind: row.kind,
            state: row.state,
            title: row.title,
            summary: row.summary,
            session_id: row.session_id,
            submitted_ms: row.submitted_ms,
            started_ms: row.started_ms,
            finished_ms: row.finished_ms,
            duration_ms: row.duration_ms,
            attempts: row.attempts,
            can_cancel: row.can_cancel,
            can_retry: row.can_retry,
        }
    }
}

impl From<JobsListResult> for OverviewJobs {
    fn from(result: JobsListResult) -> Self {
        Self {
            jobs: result.jobs.into_iter().map(Into::into).collect(),
            truncated: result.truncated,
            projects_unread: result.projects_unread,
        }
    }
}

impl From<JobHistoryEntry> for OverviewJobEvent {
    fn from(entry: JobHistoryEntry) -> Self {
        Self {
            at_ms: entry.at_ms,
            event: entry.event,
            detail: entry.detail,
        }
    }
}

impl From<JobDetail> for OverviewJobDetail {
    fn from(detail: JobDetail) -> Self {
        Self {
            job: detail.job.into(),
            control_observation: None,
            observed_gap: false,
            spec_summary: detail.spec_summary,
            history: detail.history.into_iter().map(Into::into).collect(),
            holder: detail.holder,
            output_tail: detail.output_tail,
        }
    }
}

impl From<JobView> for OverviewJobDetail {
    fn from(view: JobView) -> Self {
        Self {
            control_observation: view.selection,
            observed_gap: matches!(
                view.progress,
                Some(JobProgress::Gap | JobProgress::AttemptChangedWithGap)
            ),
            ..Self::from(view.detail)
        }
    }
}

impl From<RunningAgent> for OverviewAgent {
    fn from(agent: RunningAgent) -> Self {
        Self {
            agent_id: agent.agent_id,
            session_id: agent.session_id.to_string(),
            parent: agent.parent,
            role: agent.role,
            model: agent.model,
            state: agent.state,
            current_tool: agent.current_tool,
            started_ms: agent.started_ms,
            tool_calls: agent.tool_calls,
            can_stop: agent.can_stop,
        }
    }
}

impl From<AgentTreeNode> for OverviewGraphAgent {
    fn from(node: AgentTreeNode) -> Self {
        let state = match node.activity {
            AgentActivity::Working => "running",
            AgentActivity::WaitingOnChildren { .. } | AgentActivity::Idle => "waiting",
            AgentActivity::Completed => "done",
            AgentActivity::Failed { .. } => "failed",
            AgentActivity::Cancelled => "cancelled",
        };
        Self {
            agent_id: node.id,
            parent: node.parent,
            depth: node.depth,
            role: node.role,
            state: state.to_owned(),
            task: node.task,
            current_tool: node.last_milestone,
            started_ms: node
                .started_at
                .and_then(|at| u64::try_from(at.as_millisecond()).ok()),
            tool_calls: node.tool_calls,
            tokens: node.tokens,
            model: node.model,
            job_id: node.job_work_id,
        }
    }
}

impl From<AgentGraph> for OverviewAgentGraph {
    fn from(graph: AgentGraph) -> Self {
        let (nodes, tree_omitted) = graph
            .tree
            .map_or_else(|| (Vec::new(), 0), |tree| (tree.nodes, tree.omitted));
        let omitted = u64::try_from(tree_omitted)
            .unwrap_or(u64::MAX)
            .saturating_add(u64::from(graph.orphans_omitted));
        Self {
            revision: graph.revision,
            checked_ms: u64::try_from(graph.checked_at.as_millisecond()).unwrap_or(0),
            unchanged: graph.unchanged,
            agents: nodes.into_iter().map(Into::into).collect(),
            orphans: graph.orphans.into_iter().map(Into::into).collect(),
            omitted,
            // Der Baum bietet keine Aktion an.
            jobs: graph.jobs.map(|rows| {
                rows.into_iter()
                    .map(|row| OverviewJob {
                        can_cancel: false,
                        can_retry: false,
                        ..OverviewJob::from(row)
                    })
                    .collect()
            }),
            jobs_truncated: graph.jobs_truncated,
        }
    }
}

impl From<AgentDefinition> for OverviewAgentDef {
    fn from(def: AgentDefinition) -> Self {
        Self {
            name: def.name,
            role: def.role,
            description: def.description,
            model: def.model,
            source: def.source,
            read_only: def.read_only,
            active: def.active,
        }
    }
}

impl From<SelectedAgent> for OverviewSelectedAgent {
    fn from(selected: SelectedAgent) -> Self {
        Self {
            session_id: selected.session_id.to_string(),
            agent: selected.agent,
        }
    }
}

impl From<AgentsListResult> for OverviewAgents {
    fn from(result: AgentsListResult) -> Self {
        Self {
            running: result.running.into_iter().map(Into::into).collect(),
            library: result.library.into_iter().map(Into::into).collect(),
            startable: result.startable,
            selected: result.selected.into_iter().map(Into::into).collect(),
        }
    }
}

/// Agentenname wie in `startable`: 1..=200 Bytes, kein Steuerzeichen.
pub(crate) fn check_agent_name(name: &str) -> Result<(), MobileError> {
    if (1..=MAX_AGENT_NAME_BYTES).contains(&name.len()) && !name.chars().any(char::is_control) {
        Ok(())
    } else {
        Err(MobileError::Denied {
            detail: "Ungültiger Agentenname".to_owned(),
        })
    }
}

fn overview_call<T, F>(
    core: &MobileCore,
    isolated: bool,
    expected_link: Option<&str>,
    call: F,
) -> Result<T, MobileError>
where
    T: Send + 'static,
    F: for<'a> FnOnce(&'a dyn harw_protocol::SessionPort) -> harw_protocol::PortFuture<'a, T>
        + Send
        + 'static,
{
    feature_call(
        core,
        features::OVERVIEW,
        NO_OVERVIEW_DETAIL,
        isolated,
        expected_link,
        call,
    )
}

/// Ein Aufruf hinter `feature`; fehlt es, wird nichts gesendet und `missing` ist der Grund.
fn feature_call<T, F>(
    core: &MobileCore,
    feature: &'static str,
    missing: &str,
    isolated: bool,
    expected_link: Option<&str>,
    call: F,
) -> Result<T, MobileError>
where
    T: Send + 'static,
    F: for<'a> FnOnce(&'a dyn harw_protocol::SessionPort) -> harw_protocol::PortFuture<'a, T>
        + Send
        + 'static,
{
    core.manage_call_routed(feature, isolated, expected_link, call)
        .map_err(|error| match error {
            MobileError::Denied { detail } if detail == crate::manage::NO_MANAGE_DETAIL => {
                MobileError::Denied {
                    detail: missing.to_owned(),
                }
            }
            other => other,
        })
}

#[uniffi::export]
impl MobileCore {
    /// Bietet die aktive Verbindung die globale Jobs- und Agenten-Uebersicht an? Nie ein Fehler.
    pub fn overview_support(&self) -> bool {
        self.feature_granted(features::OVERVIEW)
    }

    /// `jobs.list`: alle Jobs des Profils, neueste zuerst; `states` leer = alle Zustaende.
    pub fn overview_jobs(
        &self,
        states: Vec<String>,
        limit: Option<u32>,
    ) -> Result<OverviewJobs, MobileError> {
        self.overview_jobs_on_link(states, limit, None)
    }

    pub fn overview_jobs_on_link(
        &self,
        states: Vec<String>,
        limit: Option<u32>,
        expected_link: Option<String>,
    ) -> Result<OverviewJobs, MobileError> {
        let params = JobsListParams { states, limit };
        overview_call(self, true, expected_link.as_deref(), move |port| {
            port.jobs_list(params)
        })
        .map(Into::into)
    }

    /// `jobs.get`: Spezifikation, Statusverlauf und Ausgabe-Ende eines Jobs.
    pub fn overview_job(&self, work_id: String) -> Result<OverviewJobDetail, MobileError> {
        self.overview_job_on_link(work_id, None)
    }

    pub fn overview_job_on_link(
        &self,
        work_id: String,
        expected_link: Option<String>,
    ) -> Result<OverviewJobDetail, MobileError> {
        check_target_id(&work_id)?;
        let params = JobTargetParams {
            work_id,
            client_msg_id: String::new(),
        };
        overview_call(self, true, expected_link.as_deref(), move |port| {
            port.job_view(params)
        })
        .map(Into::into)
    }

    /// `jobs.cancel` (Cap steer).
    pub fn overview_job_cancel(
        &self,
        work_id: String,
        client_msg_id: String,
    ) -> Result<ManageRunResult, MobileError> {
        self.overview_job_decide(work_id, client_msg_id, false, None)
    }

    /// `jobs.retry` (Cap steer): fordert einen gescheiterten oder abgebrochenen Job erneut an.
    pub fn overview_job_retry(
        &self,
        work_id: String,
        client_msg_id: String,
    ) -> Result<ManageRunResult, MobileError> {
        self.overview_job_decide(work_id, client_msg_id, true, None)
    }

    /// Apply a human decision to the exact detail captured when the dialog
    /// opened. A newer background refresh cannot supply another target.
    pub fn overview_job_decide(
        &self,
        work_id: String,
        client_msg_id: String,
        retry: bool,
        control_observation: Option<String>,
    ) -> Result<ManageRunResult, MobileError> {
        self.overview_job_decide_on_link(work_id, client_msg_id, retry, control_observation, None)
    }

    pub fn overview_job_decide_on_link(
        &self,
        work_id: String,
        client_msg_id: String,
        retry: bool,
        control_observation: Option<String>,
        expected_link: Option<String>,
    ) -> Result<ManageRunResult, MobileError> {
        check_target_id(&work_id)?;
        check_client_msg_id(&client_msg_id)?;
        let action = if retry {
            JobAction::Retry
        } else {
            JobAction::Cancel
        };
        let params = JobTargetParams {
            work_id,
            client_msg_id,
        };
        let result = overview_call(self, true, expected_link.as_deref(), move |port| {
            port.job_view_control(params, action, control_observation)
        })?;
        run_result(result, jiff::Timestamp::now())
    }

    /// `agents.list`: laufende Agenten ueber alle Sessions und die Agentenbibliothek.
    pub fn overview_agents(&self) -> Result<OverviewAgents, MobileError> {
        self.overview_agents_on_link(None)
    }

    pub fn overview_agents_on_link(
        &self,
        expected_link: Option<String>,
    ) -> Result<OverviewAgents, MobileError> {
        overview_call(self, false, expected_link.as_deref(), move |port| {
            port.agents_list(AgentsListParams {})
        })
        .map(Into::into)
    }

    /// `agents.stop` (Cap steer).
    pub fn overview_agent_stop(
        &self,
        session_id: String,
        agent_id: String,
        client_msg_id: String,
    ) -> Result<ManageRunResult, MobileError> {
        self.overview_agent_stop_on_link(session_id, agent_id, client_msg_id, None)
    }

    pub fn overview_agent_stop_on_link(
        &self,
        session_id: String,
        agent_id: String,
        client_msg_id: String,
        expected_link: Option<String>,
    ) -> Result<ManageRunResult, MobileError> {
        check_target_id(&agent_id)?;
        check_client_msg_id(&client_msg_id)?;
        let session_id = SessionId::try_from_str(session_id).map_err(|_| MobileError::Session {
            detail: "Invalid session ID".to_owned(),
        })?;
        let params = AgentStopParams {
            session_id,
            agent_id,
            client_msg_id,
        };
        let result = overview_call(self, false, expected_link.as_deref(), move |port| {
            port.agents_stop(params)
        })?;
        run_result(result, jiff::Timestamp::now())
    }

    /// Liefert die aktive Verbindung den Agentenbaum eines Chats? Nie ein Fehler.
    pub fn agent_graph_supported(&self) -> bool {
        self.feature_granted(features::AGENT_GRAPH_V1)
    }

    /// `agents.graph`: Agenten und Jobs eines Chats; `after` ist die schon gezeigte Revision.
    pub fn agent_graph_on_link(
        &self,
        session_id: String,
        after: Option<String>,
        expected_link: Option<String>,
    ) -> Result<OverviewAgentGraph, MobileError> {
        let session_id = SessionId::try_from_str(session_id).map_err(|_| MobileError::Session {
            detail: "Invalid session ID".to_owned(),
        })?;
        let params = AgentGraphParams { session_id, after };
        let asked = params.clone();
        let graph = feature_call(
            self,
            features::AGENT_GRAPH_V1,
            NO_AGENT_GRAPH_DETAIL,
            false,
            expected_link.as_deref(),
            move |port| port.agent_graph(asked),
        )?;
        graph.validate(&params).map_err(|_| MobileError::Session {
            detail: "Invalid agent graph response".to_owned(),
        })?;
        Ok(graph.into())
    }

    /// Laesst sich auf der aktiven Verbindung der Agent eines Chats waehlen? Nie ein Fehler.
    pub fn agent_selection_supported(&self) -> bool {
        self.feature_granted(features::AGENT_SELECT_V1)
    }

    /// `agents.select` (Cap steer): `agent` aus `startable`, `None` = Standardagent des Hosts.
    /// Ein Aufruf ohne Wiederholung. Ein Chat auf dem Modell dieses Geraets lehnt einen Agenten
    /// mit `reason_code = "on_device_model"` ab, ohne den Host zu fragen.
    pub fn agents_select_on_link(
        &self,
        session_id: String,
        agent: Option<String>,
        client_msg_id: String,
        expected_link: Option<String>,
    ) -> Result<ManageRunResult, MobileError> {
        check_client_msg_id(&client_msg_id)?;
        if let Some(name) = agent.as_deref() {
            check_agent_name(name)?;
        }
        let session_id = SessionId::try_from_str(session_id).map_err(|_| MobileError::Session {
            detail: "Invalid session ID".to_owned(),
        })?;
        #[cfg(feature = "local-host")]
        if agent.is_some()
            && let Some(model) = self.on_device_model(expected_link.as_deref())?
            && model.chat_runs_on_device(session_id.as_str())?
        {
            return Ok(ManageRunResult {
                ok: false,
                text: crate::local::ON_DEVICE_AGENTS.to_owned(),
                data_json: None,
                data_truncated: false,
                effect: crate::ManageEffect::Refused,
                reason_code: Some("on_device_model".to_owned()),
                stepup: None,
            });
        }
        let params = AgentSelectParams {
            session_id,
            agent,
            client_msg_id,
        };
        let result = feature_call(
            self,
            features::AGENT_SELECT_V1,
            NO_AGENT_SELECT_DETAIL,
            false,
            expected_link.as_deref(),
            move |port| port.agents_select(params),
        )?;
        run_result(result, jiff::Timestamp::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(startable: &[&str], selected: &[(&str, &str)]) -> OverviewAgents {
        AgentsListResult {
            running: Vec::new(),
            library: Vec::new(),
            startable: startable.iter().map(|name| (*name).to_owned()).collect(),
            selected: selected
                .iter()
                .map(|(session, agent)| SelectedAgent {
                    session_id: SessionId::from_str(*session),
                    agent: (*agent).to_owned(),
                })
                .collect(),
        }
        .into()
    }

    #[test]
    fn startable_and_selected_agents_keep_the_host_order() {
        let agents = listed(
            &["root-orchestrator", "coding-orchestrator", "analyst"],
            &[("sess-2", "analyst"), ("sess-1", "root-orchestrator")],
        );
        assert_eq!(
            agents.startable,
            ["root-orchestrator", "coding-orchestrator", "analyst"]
        );
        let selected: Vec<_> = agents
            .selected
            .iter()
            .map(|row| (row.session_id.as_str(), row.agent.as_str()))
            .collect();
        assert_eq!(
            selected,
            [("sess-2", "analyst"), ("sess-1", "root-orchestrator")]
        );
    }

    #[test]
    fn an_old_host_offers_no_agent_choice() -> Result<(), serde_json::Error> {
        let old: AgentsListResult = serde_json::from_str(r#"{"running":[],"library":[]}"#)?;
        let agents = OverviewAgents::from(old);
        assert!(agents.startable.is_empty() && agents.selected.is_empty());
        Ok(())
    }

    #[test]
    fn unknown_jobs_of_a_graph_stay_unknown() -> Result<(), serde_json::Error> {
        let unknown: AgentGraph = serde_json::from_str(
            r#"{"revision":"r1","checked_at":"2026-01-01T00:00:00Z","jobs":null}"#,
        )?;
        let mut none = unknown.clone();
        none.jobs = Some(Vec::new());
        assert!(OverviewAgentGraph::from(unknown).jobs.is_none());
        assert!(
            OverviewAgentGraph::from(none)
                .jobs
                .is_some_and(|jobs| jobs.is_empty())
        );
        Ok(())
    }

    #[test]
    fn jobs_of_a_graph_offer_no_action() -> Result<(), serde_json::Error> {
        let graph: AgentGraph = serde_json::from_str(concat!(
            r#"{"revision":"r1","checked_at":"2026-01-01T00:00:00Z","jobs":[{"#,
            r#""work_id":"w1","kind":"worker","state":"running","title":"t","#,
            r#""submitted_ms":1,"attempts":1,"can_cancel":true,"can_retry":true}]}"#,
        ))?;
        let jobs = OverviewAgentGraph::from(graph).jobs.unwrap_or_default();
        assert_eq!(jobs.len(), 1);
        assert!(jobs.iter().all(|job| !job.can_cancel && !job.can_retry));
        Ok(())
    }

    #[test]
    fn agent_names_are_bounded_and_printable() {
        assert!(check_agent_name("coding-orchestrator").is_ok());
        assert!(check_agent_name(&"a".repeat(MAX_AGENT_NAME_BYTES)).is_ok());
        let long = "a".repeat(MAX_AGENT_NAME_BYTES + 1);
        for bad in ["", "a\nb", "a\0", long.as_str()] {
            assert!(matches!(
                check_agent_name(bad),
                Err(MobileError::Denied { .. })
            ));
        }
    }
}
