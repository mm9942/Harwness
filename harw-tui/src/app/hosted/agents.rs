//! The agents and jobs of the selected chat as one tree. A read-only view:
//! nothing of it enters the transcript, export, command runner or model
//! context, and it stops no agent.

mod assignment;

use std::rc::Rc;
use harw_runtime::task_selection::Receipt;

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

struct AssignedDisplay {
    worker: String,
    parent: String,
    plan_attempt: u32,
    claim_attempt: u32,
    expires: jiff::Timestamp,
}

struct Read {
    assigned: Option<AssignedDisplay>,
    shown: Shown,
    stale: bool,
    asked: Option<Instant>,
    /// Only the latest queued read for this attachment may update the graph.
    pending: Option<(AttachmentRef, Arc<()>)>,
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

    /// Clear sensitive samples on a failed read, an attachment switch or
    /// timeout. Never re-use a revision that referred to the removed rows.
    fn drop_leases(&mut self) -> bool {
        if let Shown::Graph(graph) = &self.shown
            && graph.jobs.iter().flatten().any(|row| row.lease.is_some())
        {
            self.shown = Shown::Loading;
            self.assigned = None;
            return true;
        }
        false
    }

    fn revision(&self) -> Option<String> {
        match &self.shown {
            Shown::Graph(graph) => Some(graph.revision.clone()),
            _ => None,
        }
    }

    fn take(&mut self, answer: AgentsAnswer) {
        self.asked = None;
        self.pending = None;
        self.assigned = None;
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
        if self.stale {
            self.drop_leases();
        }
    }

    fn rows(&self) -> Vec<AgentRow> {
        match &self.shown {
            Shown::Graph(graph) => {
                let mut rows = graph_rows(graph);
                if let Some(link) = &self.assigned
                    && !self.stale && jiff::Timestamp::now() < link.expires
                    && let Some(worker) = rows.iter_mut().find(|r| {
                        r.id == link.worker && r.parent.as_ref() == Some(&link.parent)
                    })
                {
                    worker.status.push_str(&format!(" · {} {} · {} {}",
                        tr("agents.plan_attempt", "plan attempt"), link.plan_attempt,
                        tr("agents.job_attempt", "job attempt"), link.claim_attempt));
                }
                rows
            }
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
    fn below(&self, root: &str, width: u16, room: usize, theme: style::Theme) -> Vec<Line<'static>> {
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
                if graph.tree.as_ref().is_some_and(|t| t.nodes.iter().any(|n|
                    n.job_work_id.is_some() && !n.activity.is_terminal()
                        && (self.stale || !self.assigned.as_ref().is_some_and(|a|
                            a.worker == n.id && jiff::Timestamp::now() < a.expires))))
                {
                    notes.push(tr("agents.unverified_grants",
                        "Assignment rights unknown for jobs without a current receipt.").to_owned());
                }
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
                        jobs = job_lines(rows, (!self.stale).then_some(root),
                            graph.checked_at, width, room, theme);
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

/// A chat-scoped display, never an assignment or a permission. Suppress
/// samples once two normal poll periods have passed without confirmation.
fn current_lease<'a>(
    job: &'a WireJob,
    root: &str,
    checked_at: jiff::Timestamp,
    now: jiff::Timestamp,
) -> Option<&'a harw_protocol::session_wire::JobLeaseObservation> {
    let claim = job.lease.as_ref()?;
    let checked = u64::try_from(checked_at.as_millisecond()).ok()?;
    let wall = u64::try_from(now.as_millisecond()).ok()?;
    (job.session_id.as_deref() == Some(root)
        && job.state == "running" && job.finished_ms.is_none()
        && u128::from(wall.checked_sub(checked)?) <= 2 * POLL.as_millis()
        && claim.current_at(&job.work_id, job.attempts, job.started_ms?, checked, wall))
        .then_some(claim)
}

fn job_row(job: &WireJob, root: Option<&str>, checked_at: jiff::Timestamp) -> jobs_panel::JobRow {
    let lease = root.and_then(|id| current_lease(job, id, checked_at, jiff::Timestamp::now()));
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
        (None, _) if job.duration_ms.is_none() || (job.lease.is_some() && lease.is_none()) => None,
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
        progress: if let Some(claim) = lease {
            format!("lease #{} · worker {}", claim.job_attempt, claim.worker_id)
        } else if job.state == "blocked" {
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
    root: Option<&str>,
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
    let rows: Vec<_> = jobs.iter().map(|job| {
        let unique = root.filter(|_| jobs.iter().filter(|j| j.work_id == job.work_id).count() == 1);
        job_row(job, unique, checked_at)
    }).collect();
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
            read: RefCell::new(Read {
                assigned: None,
                pending: None,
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
        let below = read.below(self.session.id.as_str(), area.width, usize::from(area.height / 3), theme);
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
        // A legacy graph carries no trusted selection or fresh claim.
        self.receive_scoped_agents(ticket, answer, None, None);
    }

    /// Optional local host seam. Do not synthesize receipts from the wire.
    pub(super) fn receive_scoped_agents(
        &self,
        ticket: &std::sync::Weak<()>,
        answer: AgentsAnswer,
        issued_selection: Option<(&str, &Receipt)>,
        fresh: Option<&Receipt>,
    ) {
        let Some(panel) = self.agents.upgrade() else {
            return;
        };
        let mut read = panel.read.borrow_mut();
        if let Some(target) = self.agents_target(&panel.session)
            && let Some((issued, active)) = &read.pending
            && target.same(issued)
            && ticket.ptr_eq(&Arc::downgrade(active))
        {
            let link = match (&answer, issued_selection) {
                (AgentsAnswer::Graph(graph), Some((revision, receipt))) => {
                    let issued = assignment::Issued {
                        attachment: issued, ticket, revision, receipt,
                    };
                    assignment::project(&issued, &target, active, fresh, graph,
                        jiff::Timestamp::now()).and_then(|rows| Some(AssignedDisplay {
                            worker: rows.worker.id.clone(),
                            parent: rows.leader.id.clone(),
                            plan_attempt: receipt.route().attempt,
                            claim_attempt: rows.job.attempts.checked_add(1)?,
                            expires: receipt.expires().min(rows.expires),
                        }))
                }
                _ => None,
            };
            read.take(answer);
            read.assigned = link;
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
        read.pending = None;
        read.assigned = None;
        read.due = None;
        if attached && matches!(read.shown, Shown::Unsupported | Shown::Refused) {
            read.shown = Shown::Loading;
        }
        if (self.connection != "connected" || attached)
            && matches!(read.shown, Shown::Graph(_) | Shown::Flat(_))
        {
            read.stale = true;
            read.drop_leases();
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
        let expired = if let Shown::Graph(graph) = &read.shown {
            let wall = jiff::Timestamp::now();
            graph.jobs.iter().flatten().any(|row| row.lease.is_some()
                && current_lease(row, panel.session.id.as_str(), graph.checked_at, wall).is_none())
        } else {
            false
        };
        let redraw = expired && read.drop_leases();
        if let Some(target) = self.agents_target(&panel.session)
            && read.wants(now)
        {
            let ticket = Arc::new(());
            let action = Action::AgentGraph(target.clone(), read.revision(), Arc::downgrade(&ticket));
            // A full queue is no reason for a notice: the next tick asks again.
            if driver.send(&self.visit, action).is_ok() {
                read.pending = Some((target, ticket));
                read.asked = Some(now);
                read.due = Some(now + POLL);
            }
        }
        closed || redraw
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

    // Simulate a successful enqueue, without a driver or connection.
    fn issue(panel: &Panel, target: &AttachmentRef) -> std::sync::Weak<()> {
        let ticket = Arc::new(());
        let weak = Arc::downgrade(&ticket);
        panel.read.borrow_mut().pending = Some((target.clone(), ticket));
        weak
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
        let ticket = issue(&panel, &target);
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
    fn lease_display_requires_the_current_chat_read_and_live_incarnation() -> TestResult {
        let (view, _app, target, ticket) = opened();
        let now = jiff::Timestamp::now();
        let at = u64::try_from(now.as_millisecond()).map_err(ctx("time"))?;
        let mut job = WireJob {
            work_id: "job".into(), kind: "worker".into(), state: "running".into(),
            title: "Work".into(), summary: None, session_id: Some("chat".into()),
            submitted_ms: at, started_ms: Some(at), finished_ms: None, duration_ms: Some(0),
            attempts: 2, can_cancel: true, can_retry: false,
            lease: Some(harw_protocol::session_wire::JobLeaseObservation {
                work_id: "job".into(), worker_id: "executor-7".into(), job_attempt: 3,
                lease_epoch: 7, record_revision: 10, heartbeat_ms: at, expires_ms: at + 60_000,
            }),
        };
        let late = now.checked_add(jiff::SignedDuration::from_secs(7)).map_err(ctx("late"))?;
        assert!(current_lease(&job, "chat", now, late).is_none());
        assert!(current_lease(&job, "other", now, now).is_none());
        job.attempts = 1;
        assert!(current_lease(&job, "chat", now, now).is_none());
        job.attempts = 2;
        let built = Box::new(AgentGraph::build(now, agent("chat", None), Vec::new(),
            Some((vec![job], false))).map_err(ctx("graph"))?);
        view.receive_agents(&ticket, AgentsAnswer::Graph(built.clone()));
        let panel = panel(&view)?;
        let text = shown(&panel);
        assert!(text.contains("lease #3") && text.contains("executor-7"), "{text}");
        assert!(panel.read.borrow().assigned.is_none());
        view.receive_agents(&issue(&panel, &target), AgentsAnswer::Failed);
        assert!(!shown(&panel).contains("executor-7"));
        assert!(panel.read.borrow().revision().is_none());
        view.receive_agents(&issue(&panel, &target), AgentsAnswer::Graph(built));
        view.renew_agents(true);
        assert!(!shown(&panel).contains("executor-7"));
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
            lease: None,
            can_retry: false,
        };
        let (view, _app, target, ticket) = opened();
        let jobs = (0..20).map(job).collect();
        let built = graph("chat", Vec::new(), Some((jobs, false)))?;
        view.receive_agents(&ticket, AgentsAnswer::Graph(built));
        let text = shown(&panel(&view)?);
        assert!(text.contains("Job 5") && !text.contains("Job 6"), "{text}");
        assert!(text.contains("… +14"), "{text}");
        assert!(text.contains("1m00s"), "{text}");

        let built = graph("chat", Vec::new(), Some((Vec::new(), false)))?;
        let ticket = issue(panel(&view)?.as_ref(), &target);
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
        let panel = panel(&view)?;
        view.receive_agents(&issue(&panel, &target), AgentsAnswer::Failed);
        assert!(panel.read.borrow().stale);
        view.receive_agents(&issue(&panel, &target), AgentsAnswer::Graph(Box::new(unchanged)));
        assert!(!panel.read.borrow().stale);
        assert_eq!(panel.read.borrow().rows().len(), 2);

        view.receive_agents(&issue(&panel, &target), AgentsAnswer::Refused);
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
    fn graph_answers_are_specific_to_the_request_and_attachment() -> TestResult {
        let (mut view, _app, target, first) = opened();
        let panel = panel(&view)?;
        let latest = issue(&panel, &target);
        view.receive_agents(&first, AgentsAnswer::Refused);
        assert!(matches!(panel.read.borrow().shown, Shown::Loading));
        view.receive_agents(&latest, AgentsAnswer::Graph(graph("chat", Vec::new(), None)?));
        view.receive_agents(&latest, AgentsAnswer::Refused);
        assert_eq!(panel.read.borrow().rows().len(), 1);

        let late = issue(&panel, &target);
        view.target = Some(AttachmentRef::for_test(view.visit.clone(), target.session.id.clone()));
        view.receive_agents(&late, AgentsAnswer::Refused);
        assert_eq!(panel.read.borrow().rows().len(), 1);
        view.renew_agents(true);
        assert!(panel.read.borrow().stale);
        assert_eq!(late.strong_count(), 0);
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
        assert!(panel(&view)?.read.borrow().rows().is_empty());
        assert_eq!(ticket.strong_count(), 0);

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
