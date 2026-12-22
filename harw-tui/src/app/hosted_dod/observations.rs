//! A passive projection of the current hosted visit. The held response
//! ages while the operator reads it, including while a request is pending.

use super::{DodSnapshot, HostedDod, KeyCode, ReviewPage, Tab};
use harwness_sdk::DodDefenseAuditState;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Freshness {
    health: Option<bool>,
    audit: DodDefenseAuditState,
    inbox: bool,
    answerable: bool,
    sample: bool,
    rules: bool,
    timer: bool,
}

impl Freshness {
    fn read(view: &DodSnapshot, selected: usize) -> Self {
        let sample = view.current_containment(selected);
        Self {
            health: view.current_health_stale(),
            audit: view.current_defense_audit_state(),
            inbox: view.current_inbox(),
            answerable: view.current_answer_available(selected),
            sample: sample.is_some(),
            rules: sample
                .as_ref()
                .is_some_and(|s| s.network_generation.is_some()),
            timer: sample
                .as_ref()
                .is_some_and(|s| s.warden_thaw_at_unix.is_some()),
        }
    }
}

impl HostedDod {
    /// Clear a retired read before handling input. Do not retry an uncertain
    /// answer, clear local recovery metadata or reconnect in the background.
    pub(super) fn expire_observations(&mut self) -> bool {
        let Some(view) = &self.snapshot else {
            return self.freshness.take().is_some();
        };
        if view.visit_retired() {
            self.snapshot = None;
            self.freshness = None;
            self.guide.begin_read(None);
            self.draft = None;
            self.invalidate_draw();
            self.notice = "This authenticated visit ended. Reopen the original source.".into();
            return true;
        }
        let current = Freshness::read(view, self.selected);
        let changed = self.freshness.replace(current) != Some(current);
        if self.tab == Tab::Inbox && !current.answerable {
            if let Some(draft) = &mut self.draft
                && draft.answer.take().is_some()
            {
                self.notice = "Review expired. Refresh the original inbox before answering.".into();
                self.invalidate_draw();
                return true;
            }
            if changed {
                self.row_action.invalidate();
            }
        }
        changed
    }

    pub(super) fn may_answer(&self) -> bool {
        self.tab == Tab::Inbox
            && self
                .snapshot
                .as_ref()
                .is_some_and(|view| view.current_answer_available(self.selected))
    }
}

impl Tab {
    pub(super) fn scrollable(self) -> bool {
        matches!(
            self,
            Self::Findings
                | Self::Sensors
                | Self::DefenseAudit
                | Self::Decisions
                | Self::Assignments
        )
    }
}

/// A distinct scroll state keeps evidence navigation out of question review.
#[derive(Clone, Copy, Default)]
pub(super) struct EvidenceScroll(Option<ReviewPage>);

impl EvidenceScroll {
    pub(super) fn draw(&mut self, width: u16, height: u16, lines: usize) -> u16 {
        let mut next = ReviewPage {
            top: 0,
            width,
            height,
            lines,
        };
        if let Some(prev) = self.0
            && (prev.width, prev.height) == (width, height)
        {
            next.top = prev.top.min(next.last_top());
        }
        self.0 = Some(next);
        next.top
    }

    pub(super) fn turn(&mut self, key: KeyCode) {
        let Some(page) = &mut self.0 else {
            return;
        };
        let stride = page.height.saturating_sub(1).max(1);
        page.top = match key {
            KeyCode::PageUp => page.top.saturating_sub(stride),
            KeyCode::PageDown => page.top.saturating_add(stride),
            _ => page.top,
        }
        .min(page.last_top());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_control_details_remain_accessible_without_moving_an_action() {
        let mut scroll = EvidenceScroll::default();
        assert_eq!(scroll.draw(36, 4, 17), 0);
        scroll.turn(KeyCode::PageDown);
        assert_eq!(scroll.draw(36, 4, 17), 3);
        for _ in 0..10 {
            scroll.turn(KeyCode::PageDown);
        }
        assert_eq!(scroll.draw(36, 4, 17), 13);
        assert_eq!(scroll.draw(36, 4, 9), 5);
        assert_eq!(scroll.draw(42, 4, 9), 0);
        assert!(!Tab::Inbox.scrollable());
        assert!(Tab::Assignments.scrollable());
        assert!(!Tab::Receipts.scrollable());
    }
}
