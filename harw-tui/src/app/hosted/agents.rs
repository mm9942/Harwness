//! The agents and jobs of the selected chat as one tree. A read-only view:
//! nothing of it enters the transcript, export, command runner or model
//! context, and it stops no agent.

use std::rc::Rc;

use harw_protocol::agent_tree::{AgentActivity, AgentGraph, AgentTreeNode};
use harw_protocol::session_wire::{JobRow as WireJob, RunningAgent};
use harw_tool_job::JobState;
use ratatui::buffer::Buffer;
use ratatui::widgets::Widget;

use super::*;
use crate::agent_tree_live::{BudgetLimits, status_text};
use crate::history_cell::wrap_plain;
use crate::jobs_panel;
use crate::overlay_view::{OverlayOutcome, OverlayView};

/// Time between two reads while the view is open.
const POLL: Duration = Duration::from_secs(3);
/// A read without an answer for this long was dropped with its selection.
const GIVE_UP: Duration = Duration::from_secs(20);
/// Rows the tree keeps for itself, its frame included.
const TREE_ROWS: u16 = 5;

/// What a read of the agents and jobs of a chat ended with.
pub(crate) enum AgentsAnswer {
    Graph(Box<AgentGraph>),
    /// An older host: the child agents alone, without jobs.
    Flat(Vec<RunningAgent>),
    /// The host serves neither form.
    Unsupported,
    /// The host does not show the chat to this client.
    Refused,
    /// No usable answer. What is shown may be out of date.
    Failed,
}

enum Shown {
    Loading,
    Graph(Box<AgentGraph>),
    Flat(Vec<RunningAgent>),
    Unsupported,
    Refused,
}

struct Read {
    shown: Shown,
    stale: bool,
    asked: Option<Instant>,
    /// Earliest next read; none: at once.
    due: Option<Instant>,
}

impl Read {
    fn wants(&self, now: Instant) -> bool {
        !matches!(self.shown, Shown::Unsupported | Shown::Refused)
            && self
                .asked
                .is_none_or(|asked| now.saturating_duration_since(asked) > GIVE_UP)
            && self.due.is_none_or(|due| now >= due)
    }

    fn revision(&self) -> Option<String> {
        match &self.shown {
            Shown::Graph(graph) => Some(graph.revision.clone()),
            _ => None,
        }
    }

    fn take(&mut self, answer: AgentsAnswer) {
        self.asked = None;
        self.stale = false;
        match answer {
            AgentsAnswer::Graph(graph) if graph.unchanged => match &mut self.shown {
                Shown::Graph(shown) if shown.revision == graph.revision => {
                    shown.checked_at = graph.checked_at;
                }
                _ => self.stale = true,
            },
            AgentsAnswer::Graph(graph) => self.shown = Shown::Graph(graph),
            AgentsAnswer::Flat(agents) => self.shown = Shown::Flat(agents),
            AgentsAnswer::Unsupported => self.shown = Shown::Unsupported,
            AgentsAnswer::Refused => self.shown = Shown::Refused,
            AgentsAnswer::Failed => self.stale = true,
        }
    }

    fn rows(&self) -> Vec<AgentRow> {
        match &self.shown {
            Shown::Graph(graph) => graph_rows(graph),
            Shown::Flat(agents) => agents.iter().map(flat_row).collect(),
            Shown::Loading | Shown::Unsupported | Shown::Refused => Vec::new(),
        }
    }

    /// Shown in place of an empty tree.
    fn message(&self) -> &'static str {
        match &self.shown {
            Shown::Loading => tr("agents.graph_loading", "Reading agents and jobs…"),
            Shown::Unsupported => tr(
                "agents.graph_unsupported",
                "This host does not show the agents and jobs of a chat.",
            ),
            Shown::Refused => tr(
                "agents.graph_refused",
                "The agents and jobs of this chat are unavailable.",
            ),
            Shown::Graph(_) | Shown::Flat(_) => tr("agents.no_agents", "No active agents yet."),
        }
    }

    /// The notes and jobs under the tree. Jobs take at most `room` lines.
    fn below(&self, width: u16, room: usize, theme: style::Theme) -> Vec<Line<'static>> {
        let mut notes = Vec::new();
        if self.stale {
            notes.push(
                tr(
                    "agents.graph_stale",
                    "This view may be out of date. It is read again.",
                )
                .to_owned(),
            );
        }
        let mut jobs = Vec::new();
        match &self.shown {
            Shown::Graph(graph) => {
                let omitted = graph
                    .tree
                    .as_ref()
                    .map_or(0, |tree| u64::try_from(tree.omitted).unwrap_or(u64::MAX))
                    .saturating_add(u64::from(graph.orphans_omitted));
                if omitted > 0 {
                    notes.push(tr_args(
                        "agents.graph_truncated",
                        "Agents not shown: {count}",
                        &[("count", &omitted.to_string())],
                    ));
                }
                match &graph.jobs {
                    Some(rows) => {
                        jobs = job_lines(rows, graph.checked_at, width, room, theme);
                        if graph.jobs_truncated {
                            notes.push(
                                tr(
                                    "agents.graph_jobs_truncated",
                                    "This chat may have more jobs than listed.",
                                )
                                .to_owned(),
                            );
                        }
                    }
                    None => notes.push(jobs_unknown()),
                }
            }
            Shown::Flat(_) => {
                notes.push(
                    tr(
                        "agents.graph_flat",
                        "This host lists the agents without their relations.",
                    )
                    .to_owned(),
                );
                notes.push(jobs_unknown());
            }
            Shown::Loading | Shown::Unsupported | Shown::Refused => {}
        }
        notes
            .iter()
            .flat_map(|note| wrap_plain(note, width))
            .map(|line| line.style(style::dim_style(theme)))
            .chain(jobs)
            .collect()
    }
}

fn jobs_unknown() -> String {
    tr(
        "agents.graph_jobs_unknown",
        "The host cannot tell the jobs of this chat.",
    )
    .to_owned()
}

fn elapsed_ms(start: jiff::Timestamp, checked_at: jiff::Timestamp) -> Option<u64> {
    let elapsed = checked_at
        .as_millisecond()
        .checked_sub(start.as_millisecond())?;
    u64::try_from(elapsed).ok()
}

/// The display word of a state that still changes.
fn live_word(word: &str) -> String {
    match word {
        "waiting" => tr("agents.waiting", "waiting").to_owned(),
        word => status_text(word).to_owned(),
    }
}

fn graph_rows(graph: &AgentGraph) -> Vec<AgentRow> {
    let tree = graph.tree.iter().flat_map(|tree| &tree.nodes);
    tree.map(|node| node_row(node, false, graph.checked_at))
        .chain(
            graph
                .orphans
                .iter()
                .map(|node| node_row(node, node.depth == 0, graph.checked_at)),
        )
        .collect()
}

/// `lost`: the host does not know the parent of this agent.
fn node_row(node: &AgentTreeNode, lost: bool, checked_at: jiff::Timestamp) -> AgentRow {
    let (word, reason) = match &node.activity {
        AgentActivity::Working => ("running", None),
        AgentActivity::WaitingOnChildren { .. } | AgentActivity::Idle => ("waiting", None),
        AgentActivity::Completed => ("done", None),
        AgentActivity::Failed { reason } => ("failed", Some(reason.as_str())),
        AgentActivity::Cancelled => ("cancelled", None),
    };
    let finished = node.activity.is_terminal();
    let duration_ms = node
        .started_at
        .filter(|_| !finished)
        .and_then(|start| elapsed_ms(start, checked_at));
    // The tree recognizes a finished agent by the plain word.
    let mut status = if finished && !lost {
        word.to_owned()
    } else {
        live_word(word)
    };
    if let Some(elapsed) = duration_ms {
        status.push_str(" · ");
        status.push_str(&harw_tool_job::format_duration(elapsed / 1000));
    }
    if lost {
        status.push_str(" · ");
        status.push_str(tr("agents.graph_orphan", "parent unknown"));
    }
    let result = reason
        .map(sanitize_inline)
        .filter(|reason| !reason.is_empty())
        .or_else(|| {
            (finished && lost).then(|| tr("agents.no_result", "No result yet.").to_owned())
        });
    AgentRow {
        id: node.id.clone(),
        // Only a row that exists can be selected as the parent.
        parent: node.parent.clone().filter(|_| !lost),
        role: sanitize_inline(&node.role),
        depth: usize::try_from(node.depth).unwrap_or(usize::MAX),
        status,
        task: node.task.as_deref().map(sanitize_inline),
        tokens: node.tokens,
        tool_calls: node.tool_calls,
        duration_ms,
        budget: "—".to_owned(),
        result,
        can_stop: false,
        budget_limits: BudgetLimits::default(),
        live: None,
    }
}

fn flat_row(agent: &RunningAgent) -> AgentRow {
    AgentRow {
        id: agent.agent_id.clone(),
        parent: None,
        role: sanitize_inline(&agent.role),
        depth: 0,
        status: match agent.state.as_str() {
            "waiting" => live_word("waiting"),
            state => sanitize_inline(state),
        },
        task: None,
        tokens: None,
        tool_calls: Some(agent.tool_calls),
        duration_ms: None,
        budget: "—".to_owned(),
        result: None,
        can_stop: false,
        budget_limits: BudgetLimits::default(),
        live: None,
    }
}

fn job_row(job: &WireJob, checked_at: jiff::Timestamp) -> jobs_panel::JobRow {
    let state = match job.state.as_str() {
        "queued" | "blocked" => JobState::Queued,
        "running" => JobState::Running,
        "succeeded" => JobState::Succeeded,
        "failed" | "timed_out" => JobState::Failed,
        "cancelled" => JobState::Stopped,
        _ => JobState::Unknown,
    };
    let failed = state == JobState::Failed;
    // An unchanged answer does not repeat how long the job runs.
    let duration_ms = match (job.finished_ms, job.started_ms) {
        (None, Some(start)) => i64::try_from(start)
            .ok()
            .and_then(|start| jiff::Timestamp::from_millisecond(start).ok())
            .and_then(|start| elapsed_ms(start, checked_at)),
        _ => job.duration_ms,
    };
    jobs_panel::JobRow {
        id: sanitize_inline(&job.work_id),
        name: sanitize_inline(&job.title),
        state,
        suspended: false,
        suspension_unresolved: false,
        progress: if job.state == "blocked" {
            job.state.clone()
        } else {
            "—".to_owned()
        },
        runtime: duration_ms.map_or_else(
            || "—".to_owned(),
            |ms| harw_tool_job::format_duration(ms / 1000),
        ),
        active: matches!(state, JobState::Queued | JobState::Running),
        failed,
        reason: job
            .summary
            .as_deref()
            .filter(|_| failed)
            .map(sanitize_inline),
        reason_source: None,
        origin: None,
        cgroup: None,
        cgroup_observation: None,
        ended_at: None,
        child_link: jobs_panel::ChildRunLink::NotAChild,
    }
}

fn job_lines(
    jobs: &[WireJob],
    checked_at: jiff::Timestamp,
    width: u16,
    room: usize,
    theme: style::Theme,
) -> Vec<Line<'static>> {
    let dim = style::dim_style(theme);
    if jobs.is_empty() {
        return vec![Line::from(tr("mission.no_jobs", "No jobs.")).style(dim)];
    }
    let width = usize::from(width);
    let rows: Vec<_> = jobs.iter().map(|job| job_row(job, checked_at)).collect();
    let active = rows.iter().filter(|row| row.active).count();
    let space = room.saturating_sub(1);
    let shown = if rows.len() > space {
        space.saturating_sub(1)
    } else {
        rows.len()
    };
    let mut lines = vec![jobs_panel::group_header_line(
        active,
        rows.len(),
        width,
        theme,
    )];
    lines.extend(
        rows.iter()
            .take(shown)
            .map(|row| jobs_panel::job_line(row, false, width, theme)),
    );
    if shown < rows.len() {
        lines.push(Line::from(format!("  … +{}", rows.len() - shown)).style(dim));
    }
    lines
}

pub(super) struct Panel {
    session: SessionRef,
    /// Marks the answers that belong to this view.
    ticket: Arc<()>,
    read: RefCell<Read>,
    tree: RefCell<AgentTree>,
}

impl std::fmt::Debug for Panel {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Agents of a hosted chat")
    }
}

impl Panel {
    fn new(session: SessionRef) -> Rc<Self> {
        Rc::new(Self {
            session,
            ticket: Arc::new(()),
            read: RefCell::new(Read {
                shown: Shown::Loading,
                stale: false,
                asked: None,
                due: None,
            }),
            tree: RefCell::new(AgentTree::default()),
        })
    }
}

impl OverlayView for Rc<Panel> {
    fn render(&self, area: Rect, buf: &mut Buffer, theme: style::Theme) {
        let read = self.read.borrow();
        let below = read.below(area.width, usize::from(area.height / 3), theme);
        let foot = u16::try_from(below.len())
            .unwrap_or(u16::MAX)
            .min(area.height.saturating_sub(TREE_ROWS));
        let top = Rect {
            height: area.height - foot,
            ..area
        };
        let block = Block::default().borders(Borders::ALL).title(tr(
            "agents.graph_title",
            " Agents and jobs · ↑↓ select · ←→ tree · Enter details · Esc back ",
        ));
        let rows = read.rows();
        if rows.is_empty() {
            Paragraph::new(read.message())
                .wrap(Wrap { trim: false })
                .block(block)
                .render(top, buf);
        } else {
            self.tree.borrow().render(top, buf, theme, &rows);
            // Over the frame of the local tree, whose title offers a stop.
            block.render(top, buf);
        }
        let bottom = Rect {
            y: top.y.saturating_add(top.height),
            height: foot,
            ..area
        };
        Paragraph::new(below).render(bottom, buf);
    }

    fn on_key(&mut self, key: KeyEvent) -> OverlayOutcome {
        let rows = self.read.borrow().rows();
        match self.tree.borrow_mut().handle_key(key, &rows) {
            AgentTreeAction::Close => OverlayOutcome::Close,
            AgentTreeAction::Stay | AgentTreeAction::Stop(_) => OverlayOutcome::Stay,
        }
    }
}

impl View {
    /// Whether `session` still is the chat on the screen and nothing asks the
    /// user for a decision. A lost connection alone does not matter.
    fn agents_match(&self, app: &ChatApp, session: &SessionRef) -> bool {
        !self.switching
            && self.connection != "access revoked"
            && self.caps.observe
            && self.selected.as_ref() == Some(session)
            && app.session_id() == &session.id
            && app.approval.pending_approval_dialog.is_none()
            && self.question.is_none()
    }

    /// The attachment to read `session` through, while there is one.
    fn agents_target(&self, session: &SessionRef) -> Option<AttachmentRef> {
        self.target
            .clone()
            .filter(|target| self.connection == "connected" && &target.session == session)
    }

    pub(super) fn open_agents(&mut self, app: &mut ChatApp, driver: &Driver) {
        let session = self.selected.clone().filter(|session| {
            self.agents_match(app, session)
                && self.agents_target(session).is_some()
                && app.session_ui.overlay.is_none()
        });
        let Some(session) = session else {
            let text = tr_for(
                app.language,
                "dialogs.session_not_connected",
                "Connect to a hosted chat first.",
            );
            Self::notice(app, text);
            return;
        };
        let panel = Panel::new(session);
        self.agents = Rc::downgrade(&panel);
        app.open_overlay_view(Box::new(panel));
        self.poll_agents(app, driver);
    }

    pub(super) fn receive_agents(&self, ticket: &std::sync::Weak<()>, answer: AgentsAnswer) {
        // Only the open view owns the ticket, so a late answer is dropped.
        if let Some(panel) = self.agents.upgrade()
            && ticket.ptr_eq(&Arc::downgrade(&panel.ticket))
        {
            panel.read.borrow_mut().take(answer);
        }
    }

    /// The connection changed or, with `attached`, the chat was attached: a
    /// read under way may never be answered. Another attachment may also be
    /// allowed what the last one was not.
    pub(super) fn renew_agents(&self, attached: bool) {
        let Some(panel) = self.agents.upgrade() else {
            return;
        };
        let mut read = panel.read.borrow_mut();
        read.asked = None;
        read.due = None;
        if attached && matches!(read.shown, Shown::Unsupported | Shown::Refused) {
            read.shown = Shown::Loading;
        }
        if self.connection != "connected"
            && !matches!(read.shown, Shown::Unsupported | Shown::Refused)
        {
            read.stale = true;
        }
    }

    pub(super) fn dismiss_stale_agents(&self, app: &mut ChatApp) -> bool {
        let Some(panel) = self.agents.upgrade() else {
            return false;
        };
        if self.agents_match(app, &panel.session) {
            return false;
        }
        app.session_ui.overlay = None;
        app.viewport.full_redraw.set(true);
        true
    }

    /// Reads again when it is time, only while the view is open. True asks for
    /// a new frame.
    pub(super) fn poll_agents(&self, app: &mut ChatApp, driver: &Driver) -> bool {
        let closed = self.dismiss_stale_agents(app);
        let Some(panel) = self.agents.upgrade() else {
            return closed;
        };
        let now = Instant::now();
        let mut read = panel.read.borrow_mut();
        if let Some(target) = self.agents_target(&panel.session)
            && read.wants(now)
        {
            let ticket = Arc::downgrade(&panel.ticket);
            let action = Action::AgentGraph(target, read.revision(), ticket);
            // A full queue is no reason for a notice: the next tick asks again.
            if driver.send(&self.visit, action).is_ok() {
                read.asked = Some(now);
                read.due = Some(now + POLL);
            }
        }
        closed
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::{TestError, TestResult, ctx, display_buffer_text};
    use harw_protocol::agent_tree::{AgentRunKind, AgentTerminal, GraphAgent};

    use super::*;

    fn agent(id: &str, parent: Option<&str>) -> GraphAgent {
        GraphAgent {
            id: id.into(),
            parent: parent.map(str::to_owned),
            role: format!("role-{id}"),
            kind: AgentRunKind::Foreground,
            own_turn_active: true,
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

    fn graph(
        root: &str,
        agents: Vec<GraphAgent>,
        jobs: Option<(Vec<WireJob>, bool)>,
    ) -> TestResult<Box<AgentGraph>> {
        let checked_at = jiff::Timestamp::from_second(1_000).map_err(ctx("time"))?;
        AgentGraph::build(checked_at, agent(root, None), agents, jobs)
            .map(Box::new)
            .map_err(ctx("graph"))
    }

    fn shown(panel: &Rc<Panel>) -> String {
        let area = Rect::new(0, 0, 90, 24);
        let mut buffer = Buffer::empty(area);
        panel.render(area, &mut buffer, style::Theme::Dark);
        display_buffer_text(&buffer)
    }

    /// A view on a connected chat with the open panel.
    fn opened() -> (View, ChatApp, AttachmentRef, std::sync::Weak<()>) {
        let visit = Visit::new();
        let target = AttachmentRef::for_test(visit.clone(), SessionId::from_str("chat"));
        let mut view = View::new("local".into(), visit);
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&target, true)),
        );
        view.apply(&mut app, DriverEvent::Connection("connected"));
        let panel = Panel::new(target.session.clone());
        let ticket = Arc::downgrade(&panel.ticket);
        view.agents = Rc::downgrade(&panel);
        app.open_overlay_view(Box::new(panel));
        (view, app, target, ticket)
    }

    fn panel(view: &View) -> TestResult<Rc<Panel>> {
        view.agents.upgrade().ok_or(TestError::Missing("panel"))
    }

    #[test]
    fn orphans_bounds_and_unknown_jobs_are_named() -> TestResult {
        let mut child = agent("child", Some("chat"));
        child.started_at = Some(jiff::Timestamp::from_second(925).map_err(ctx("time"))?);
        let mut failed = agent("failed", Some("chat"));
        failed.terminal = Some(AgentTerminal::Failed("no route".into()));
        let mut built = graph(
            "chat",
            vec![child, failed, agent("lost", Some("ghost"))],
            None,
        )?;
        built.orphans_omitted = 7;
        let rows = graph_rows(&built);
        let places: Vec<_> = rows
            .iter()
            .map(|row| (row.id.as_str(), row.depth, row.parent.as_deref()))
            .collect();
        assert_eq!(
            places,
            [
                ("chat", 0, None),
                ("child", 1, Some("chat")),
                ("failed", 1, Some("chat")),
                ("lost", 0, None),
            ]
        );
        assert_eq!(rows[1].status, "running · 1m15s");
        assert_eq!(rows[1].tokens, None);
        assert_eq!(rows[1].tool_calls, None);
        assert_eq!(rows[2].status, "failed");
        assert_eq!(rows[2].result.as_deref(), Some("no route"));
        assert_eq!(rows[3].status, "running · parent unknown");
        assert!(rows.iter().all(|row| !row.can_stop));

        let (view, _app, _, ticket) = opened();
        view.receive_agents(&ticket, AgentsAnswer::Graph(built));
        let text = shown(&panel(&view)?);
        assert!(text.contains("Agents not shown: 7"), "{text}");
        assert!(text.contains("cannot tell the jobs"), "{text}");
        assert!(!text.contains("No jobs."), "{text}");
        assert!(!text.contains("stop"), "{text}");
        Ok(())
    }

    #[test]
    fn jobs_keep_to_a_third_and_none_is_not_unknown() -> TestResult {
        let job = |id: usize| WireJob {
            work_id: format!("job-{id}"),
            kind: "worker".into(),
            state: "running".into(),
            title: format!("Job {id}"),
            summary: None,
            session_id: None,
            submitted_ms: 1,
            started_ms: Some(940_000),
            finished_ms: None,
            duration_ms: Some(1),
            attempts: 1,
            can_cancel: true,
            can_retry: false,
        };
        let (view, _app, _, ticket) = opened();
        let jobs = (0..20).map(job).collect();
        let built = graph("chat", Vec::new(), Some((jobs, false)))?;
        view.receive_agents(&ticket, AgentsAnswer::Graph(built));
        let text = shown(&panel(&view)?);
        assert!(text.contains("Job 5") && !text.contains("Job 6"), "{text}");
        assert!(text.contains("… +14"), "{text}");
        assert!(text.contains("1m00s"), "{text}");

        let built = graph("chat", Vec::new(), Some((Vec::new(), false)))?;
        view.receive_agents(&ticket, AgentsAnswer::Graph(built));
        assert!(shown(&panel(&view)?).contains("No jobs."));
        Ok(())
    }

    #[test]
    fn an_unchanged_answer_keeps_the_rows_and_a_refusal_clears_them() -> TestResult {
        let (view, _app, target, ticket) = opened();
        let built = graph("chat", vec![agent("child", Some("chat"))], None)?;
        let mut unchanged = built.clone().since(Some(&built.revision));
        unchanged.checked_at = jiff::Timestamp::from_second(2_000).map_err(ctx("time"))?;
        view.receive_agents(&ticket, AgentsAnswer::Graph(built));
        view.receive_agents(&ticket, AgentsAnswer::Failed);
        let panel = panel(&view)?;
        assert!(panel.read.borrow().stale);
        view.receive_agents(&ticket, AgentsAnswer::Graph(Box::new(unchanged)));
        assert!(!panel.read.borrow().stale);
        assert_eq!(panel.read.borrow().rows().len(), 2);

        view.receive_agents(&ticket, AgentsAnswer::Refused);
        assert!(panel.read.borrow().rows().is_empty());
        assert!(!panel.read.borrow().wants(Instant::now()));
        let text = shown(&panel);
        assert!(
            text.contains("unavailable") && !text.contains("role-"),
            "{text}"
        );
        // A new attachment of the same chat asks again.
        assert!(view.agents_target(&target.session).is_some());
        view.renew_agents(true);
        assert!(panel.read.borrow().wants(Instant::now()));
        Ok(())
    }

    #[test]
    fn a_closed_view_takes_no_late_answer_and_leaves_no_trace() -> TestResult {
        let (mut view, mut app, target, ticket) = opened();
        let history = app.session_ui.export_entries.clone();
        // A lost connection keeps the view, the same chat may return.
        view.apply(&mut app, DriverEvent::Connection("disconnected"));
        assert!(app.session_ui.overlay.is_some());
        assert!(view.agents_target(&target.session).is_none());
        let built = graph("chat", vec![agent("child", Some("chat"))], None)?;
        view.apply(
            &mut app,
            DriverEvent::AgentGraph(ticket.clone(), AgentsAnswer::Graph(built.clone())),
        );
        assert_eq!(panel(&view)?.read.borrow().rows().len(), 2);

        view.apply(&mut app, DriverEvent::Connection("access revoked"));
        assert!(app.session_ui.overlay.is_none());
        assert_eq!(ticket.strong_count(), 0);
        view.apply(
            &mut app,
            DriverEvent::AgentGraph(ticket, AgentsAnswer::Graph(built)),
        );
        assert!(app.session_ui.overlay.is_none());
        assert_eq!(app.session_ui.export_entries, history);
        Ok(())
    }
}
