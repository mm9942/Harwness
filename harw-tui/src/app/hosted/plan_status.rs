//! A temporary read-only view. No board data enters the transcript, export,
//! command runner, model context or durable receipt journal.

use std::rc::Rc;

use harw_protocol::plan_status::PlanStatusReply;
use ratatui::buffer::Buffer;

use super::*;
use crate::history_cell::wrap_plain;
use crate::hosted::PlanSnapshot;
use crate::overlay_view::{
    OverlayOutcome, OverlayView, content_height, is_down, is_up, render_panel,
};

enum Read {
    Pending,
    Unavailable,
    Ready(Box<PlanSnapshot>),
}

pub(super) struct Panel {
    target: AttachmentRef,
    head: Cursor,
    ticket: Arc<()>,
    read: RefCell<Read>,
    scroll: Cell<usize>,
    last: Cell<usize>,
}

impl std::fmt::Debug for Panel {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Plan status")
    }
}

impl Panel {
    fn new(target: AttachmentRef, head: Cursor) -> Rc<Self> {
        Rc::new(Self {
            target,
            head,
            ticket: Arc::new(()),
            read: RefCell::new(Read::Pending),
            scroll: Cell::new(0),
            last: Cell::new(0),
        })
    }
}

impl View {
    fn status_matches(&self, app: &ChatApp, target: &AttachmentRef, head: Cursor) -> bool {
        !self.switching
            && self.connection == "connected"
            && self.caps.observe
            && self
                .state
                .as_ref()
                .is_some_and(|state| !state.is_terminal())
            && self.status_head == head
            && self.head.is_some_and(|ready| {
                ready.generation == head.generation && ready.durable == head.durable
            })
            && target.belongs_to(&self.visit)
            && self
                .target
                .as_ref()
                .is_some_and(|current| current.same(target))
            && self.selected.as_ref() == Some(&target.session)
            && app.session_id() == &target.session.id
            && app.approval.pending_approval_dialog.is_none()
            && self.question.is_none()
    }

    pub(super) fn open_status(&mut self, app: &mut ChatApp, driver: &Driver) {
        let head = self.status_head;
        let Some(target) = self.target.clone().filter(|target| {
            self.status_matches(app, target, head) && app.session_ui.overlay.is_none()
        }) else {
            Self::notice(
                app,
                "Select a connected session and wait for its history to load.",
            );
            return;
        };
        let panel = Panel::new(target, head);
        let action = Action::PlanStatus(panel.target.clone(), head, Arc::downgrade(&panel.ticket));
        if self.send(app, driver, action) {
            self.plan_status = Rc::downgrade(&panel);
            app.open_overlay_view(Box::new(panel));
        }
    }

    pub(super) fn receive_status(
        &self,
        ticket: &std::sync::Weak<()>,
        snapshot: Option<Box<PlanSnapshot>>,
    ) {
        // Only the open dialog owns the ticket. Esc, a replacement dialog
        // or a new selection cancels delivery even for the same session ID.
        if let Some(panel) = self.plan_status.upgrade()
            && ticket.ptr_eq(&Arc::downgrade(&panel.ticket))
        {
            let mut state = panel.read.borrow_mut();
            if matches!(*state, Read::Pending) {
                *state = snapshot
                    .filter(|status| status.matches(&panel.target.session.id, panel.head))
                    .map_or(Read::Unavailable, Read::Ready);
            }
        }
    }

    pub(super) fn dismiss_stale_status(&self, app: &mut ChatApp) -> bool {
        let Some(panel) = self.plan_status.upgrade() else {
            return false;
        };
        if !self.status_matches(app, &panel.target, panel.head)
            || matches!(&*panel.read.borrow(), Read::Ready(status) if !status.fresh())
        {
            app.session_ui.overlay = None;
            app.viewport.full_redraw.set(true);
            return true;
        }
        false
    }
}

fn rows(reply: &PlanStatusReply, expires: jiff::Timestamp, width: u16) -> Vec<Line<'static>> {
    let mut text = vec![format!(
        "Session {} · checked {}",
        sanitize_inline(reply.session_id.as_str()),
        reply.checked_at
    )];
    if let Some(goal) = &reply.goal {
        text.push(format!(
            "Goal {} · Rev {} · {}",
            goal.id,
            goal.revision,
            goal.status.as_str()
        ));
    }
    if let Some(plan) = &reply.plan {
        text.push(format!(
            "Plan {} · Rev {} · {}/{} completed · {} blocked",
            plan.id, plan.revision, plan.completed, plan.total, plan.blocked
        ));
    }
    if let Some(board) = &reply.kanban {
        text.push(format!("Kanban {} · {} cards", board.id, board.total));
        text.push(format!("Board revision {}", board.revision));
        match (board.completed, board.blocked) {
            (Some(done), Some(blocked)) => {
                text.push(format!("{done} completed · {blocked} blocked"))
            }
            _ => text.push("Card status unavailable".to_owned()),
        }
    }
    text.push(format!("Access expires {expires}"));
    wrap_plain(&text.join("\n"), width)
}

impl OverlayView for Rc<Panel> {
    fn render(&self, area: Rect, buf: &mut Buffer, theme: style::Theme) {
        let width = area.width.saturating_sub(2).max(1);
        let projected = match &*self.read.borrow() {
            Read::Pending => Some(wrap_plain("Checking access…", width)),
            Read::Unavailable => None,
            Read::Ready(status) => status.project(|reply, expires| rows(reply, expires, width)),
        };
        let lines = projected.unwrap_or_else(|| {
            self.read.replace(Read::Unavailable);
            wrap_plain("Plan status is unavailable for this session.", width)
        });
        self.last
            .set(lines.len().saturating_sub(content_height(area, false)));
        self.scroll.set(self.scroll.get().min(self.last.get()));
        render_panel(
            area,
            buf,
            theme,
            "Plan status",
            None,
            &lines,
            self.scroll.get(),
            "↑↓ Scroll · Esc Close",
        );
    }

    fn on_key(&mut self, key: KeyEvent) -> OverlayOutcome {
        if is_up(&key) {
            self.scroll.set(self.scroll.get().saturating_sub(1));
        } else if is_down(&key) {
            self.scroll
                .set((self.scroll.get() + 1).min(self.last.get()));
        } else {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => return OverlayOutcome::Close,
                KeyCode::Home => self.scroll.set(0),
                KeyCode::End => self.scroll.set(self.last.get()),
                _ => {}
            }
        }
        OverlayOutcome::Stay
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::{TestResult, ctx};
    use harw_protocol::plan_status::{GoalPhaseV1, GoalStatusV1, KanbanStatusV1, PlanStatusV1};

    use super::*;

    #[test]
    fn grant_bound_aliases_and_unknown_card_counts_stay_distinct() -> TestResult {
        let checked_at = jiff::Timestamp::now();
        let reply = PlanStatusReply {
            session_id: SessionId::from_str("local-session"),
            head: Cursor::start(4),
            binding: "f".repeat(64),
            checked_at,
            expires_at: checked_at
                .checked_add(jiff::SignedDuration::from_secs(30))
                .map_err(ctx("status expiry"))?,
            goal: Some(GoalStatusV1 {
                id: "a".repeat(16),
                revision: 3,
                status: GoalPhaseV1::Active,
            }),
            plan: Some(PlanStatusV1 {
                id: "b".repeat(16),
                revision: 8,
                total: 4,
                completed: 2,
                blocked: 1,
            }),
            kanban: Some(KanbanStatusV1 {
                id: "c".repeat(16),
                revision: "d".repeat(64),
                total: 6,
                completed: None,
                blocked: None,
            }),
        };
        reply
            .validate_for(&harw_protocol::plan_status::PlanStatusRequest {
                session_id: reply.session_id.clone(),
                head: reply.head,
                expected_binding: Some(reply.binding.clone()),
            })
            .map_err(ctx("granted status"))?;
        let text = rows(&reply, reply.expires_at, 40)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains("Goal aaaaaaaaaaaaaaaa · Rev 3 · active"));
        assert!(text.contains("Plan bbbbbbbbbbbbbbbb · Rev 8 · 2/4 completed · 1 blocked"));
        assert!(text.contains("Kanban cccccccccccccccc · 6 cards"));
        assert!(text.contains("Card status unavailable"));
        assert!(!text.contains("0 completed"));
        assert!(!text.contains("ffffffff"));
        Ok(())
    }

    #[test]
    fn changing_head_dismisses_the_dialog_without_history_or_late_output() {
        let visit = Visit::new();
        let target = AttachmentRef::for_test(visit.clone(), SessionId::new());
        let mut view = View::new("local".into(), visit);
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let head = Cursor::start(4);
        let mut attached = attachment_for_test(&target, true);
        attached.ready_head = Some(head);
        attached.status_head = head;
        view.apply(&mut app, DriverEvent::Attached(attached));
        view.apply(&mut app, DriverEvent::Connection("connected"));
        let history = app.session_ui.export_entries.clone();
        let panel = Panel::new(target.clone(), head);
        let ticket = Arc::downgrade(&panel.ticket);
        view.plan_status = Rc::downgrade(&panel);
        app.open_overlay_view(Box::new(panel));
        assert!(!view.dismiss_stale_status(&mut app));
        let next = Cursor { live: 1, ..head };
        let frame = harw_protocol::FrameEnvelope {
            session_id: target.session.id.clone(),
            cursor: next,
            frame: SessionFrame::Heartbeat,
        };
        view.apply(&mut app, DriverEvent::Frame(target, frame, Some(head)));
        assert_eq!(view.head, Some(head));
        assert_eq!(ticket.strong_count(), 0);
        view.apply(&mut app, DriverEvent::PlanStatus(ticket, None));
        assert!(app.session_ui.overlay.is_none());
        assert_eq!(app.session_ui.export_entries, history);
        assert!(app.session_ui.pending_fetches.is_empty());
    }
}
