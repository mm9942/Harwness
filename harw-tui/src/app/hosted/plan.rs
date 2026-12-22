//! Read-only plan history for the selected hosted transcript.

use harw_protocol::FrameEnvelope;
use harw_protocol::session_projection::PlanUpdateV1;

use super::*;
use crate::export::{ExportAgentRef, redact_text};
use crate::history_cell::wrap_plain;

/// A resume retains the transcript. A new transcript gets a new history,
/// even when a different worker has the same host-local session ID.
#[derive(Default)]
pub(super) struct History {
    latest: HashMap<(Option<SessionId>, String), (Cursor, u64)>,
}

impl History {
    pub(super) fn apply(&mut self, app: &mut ChatApp, envelope: &FrameEnvelope) {
        let Some(update) = PlanUpdateV1::from_frame(envelope) else {
            return;
        };
        // A live update and its durable copy may have different cursors.
        // Distinct plans, authors and revisions can also share one cursor.
        let key = (update.agent.clone(), update.plan_id.clone());
        if self.latest.get(&key).is_some_and(|&(cursor, revision)| {
            update.cursor < cursor || update.revision <= revision
        }) {
            return;
        }
        self.latest.insert(key, (update.cursor, update.revision));

        let session = sanitize_inline(update.session_id.as_str());
        let agent = update.agent.map(|id| ExportAgentRef {
            agent_id: sanitize_inline(id.as_str()),
            role: None,
            // A nested agent's direct parent need not be the root.
            parent_id: None,
        });
        let mut title = format!(
            "Plan {} · Rev {} · Session {session}",
            update.plan_id, update.revision
        );
        if let Some(child) = &agent {
            title.push_str(" · Child ");
            title.push_str(&child.agent_id);
        }
        let summary = sanitize_inline(&redact_text(&update.summary));
        app.close_tool_group();
        app.push_cell(Box::new(PlanCell(format!("{title}\n{summary}"))));
        app.session_ui
            .export_entries
            .push(ExportEntry::Plan(ExportPlanEntry {
                plan_id: Some(update.plan_id),
                revision: Some(update.revision),
                summary,
                steps: Vec::new(),
                status: None,
                agent,
            }));
    }
}

#[derive(Debug)]
struct PlanCell(String);

impl HistoryCell for PlanCell {
    fn display_lines(&self, width: u16, _theme: style::Theme) -> Vec<Line<'static>> {
        wrap_plain(&self.0, width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attach(view: &mut View, app: &mut ChatApp, reference: &AttachmentRef, reset: bool) {
        view.apply(
            app,
            DriverEvent::Attached(attachment_for_test(reference, reset)),
        );
        view.apply(app, DriverEvent::Connection("connected"));
    }

    fn update(
        reference: &AttachmentRef,
        agent: Option<&SessionId>,
        revision: u64,
        summary: &str,
        cursor: Cursor,
    ) -> FrameEnvelope {
        let event = TurnEvent::PlanUpdated {
            plan_id: "release".into(),
            revision,
            summary: summary.into(),
        };
        FrameEnvelope {
            session_id: reference.session.id.clone(),
            cursor,
            frame: match agent {
                Some(id) => SessionFrame::Child {
                    agent: id.clone(),
                    parent: Some(SessionId::from_str("intermediate")),
                    role: "untrusted role".into(),
                    event,
                },
                None => SessionFrame::Turn(event),
            },
        }
    }

    #[test]
    fn root_and_child_plan_revisions_render_and_export_once_across_replay() {
        let visit = Visit::new();
        let reference = AttachmentRef::for_test(visit.clone(), SessionId::from_str("root"));
        let mut view = View::new("worker".into(), visit);
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        attach(&mut view, &mut app, &reference, true);
        let child = SessionId::from_str("child-1");
        let live = Cursor {
            generation: 4,
            durable: 16,
            live: 3,
        };
        let durable = Cursor {
            generation: 4,
            durable: 17,
            live: 0,
        };
        let first = update(&reference, None, 3, "main", live);
        view.apply(&mut app, DriverEvent::Frame(reference.clone(), first, None));
        assert_eq!(view.head, None);
        for frame in [
            update(&reference, None, 3, "main", durable),
            update(&reference, None, 2, "stale", durable),
            update(&reference, Some(&child), 3, "nested", durable),
            update(&reference, Some(&child), 3, "conflict", durable),
            update(&reference, None, 4, "next", durable),
        ] {
            view.apply(
                &mut app,
                DriverEvent::Frame(reference.clone(), frame, Some(durable)),
            );
        }
        assert_eq!(view.head, Some(durable));
        assert_eq!(view.caps, ClientCaps::OBSERVE);
        assert_eq!(app.cells_len(), 4);
        assert!(matches!(
            app.session_ui.export_entries.as_slice(),
            [ExportEntry::System(_), ExportEntry::Plan(root), ExportEntry::Plan(nested), ExportEntry::Plan(next)]
                if root.plan_id.as_deref() == Some("release")
                    && root.revision == Some(3) && root.summary == "main" && root.agent.is_none()
                    && nested.revision == Some(3) && nested.summary == "nested"
                    && nested.agent.as_ref().is_some_and(|agent| agent.agent_id == "child-1"
                        && agent.parent_id.is_none() && agent.role.is_none())
                    && next.revision == Some(4) && next.summary == "next" && next.agent.is_none()
        ));
        let rendered = app.conversation.cells[2]
            .display_lines(22, style::Theme::Dark)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            rendered,
            "Plan release · Rev 3 · Session root · Child child-1 nested"
        );
    }

    #[test]
    fn stale_foreign_and_malformed_plans_cannot_replace_the_current_attachment() {
        let visit = Visit::new();
        let root = SessionId::new();
        let old = AttachmentRef::for_test(visit.clone(), root.clone());
        let current = AttachmentRef::for_test(visit.clone(), root.clone());
        let foreign = AttachmentRef::for_test(Visit::new(), root.clone());
        let mut view = View::new("worker".into(), visit.clone());
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let cursor = Cursor::start(3);
        let deliver =
            |target: &AttachmentRef, frame| DriverEvent::Frame(target.clone(), frame, Some(cursor));
        attach(&mut view, &mut app, &old, true);
        view.apply(
            &mut app,
            deliver(&old, update(&old, None, 3, "first", cursor)),
        );
        attach(&mut view, &mut app, &current, false);
        let late = update(&current, None, 99, "not current", cursor);
        view.apply(&mut app, deliver(&old, late.clone()));
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&foreign, true)),
        );
        view.apply(&mut app, deliver(&foreign, late.clone()));
        let mut wrong = late;
        wrong.session_id = SessionId::new();
        view.apply(&mut app, deliver(&current, wrong));
        assert_eq!(view.head, None);
        for frame in [
            update(&current, None, 99, "unsafe\x1b[2J", cursor),
            update(&current, Some(&root), 99, "aliased child", cursor),
            update(&current, None, 3, "first", cursor),
            update(&current, None, 4, "second", cursor),
        ] {
            view.apply(&mut app, deliver(&current, frame));
        }
        view.apply(&mut app, DriverEvent::Connection("access revoked"));
        view.apply(
            &mut app,
            deliver(&current, update(&current, None, 5, "revoked", cursor)),
        );
        assert_eq!(view.head, None);
        assert_eq!(app.cells_len(), 3);
        assert!(matches!(
            app.session_ui.export_entries.as_slice(),
            [ExportEntry::System(_), ExportEntry::Plan(first), ExportEntry::Plan(second)]
                if first.summary == "first" && second.summary == "second"
        ));
        let next = AttachmentRef::for_test(visit, SessionId::new());
        attach(&mut view, &mut app, &next, true);
        view.apply(
            &mut app,
            deliver(&next, update(&next, None, 1, "new", cursor)),
        );
        assert!(matches!(
            app.session_ui.export_entries.as_slice(),
            [ExportEntry::System(_), ExportEntry::Plan(plan)] if plan.summary == "new"
        ));
    }
}
